//! The order law of the delta stream (wire-contract §7.1): the frames a
//! subscriber receives are one chain from the root it was acked at to the
//! corpus as it stands, and a write door's commit is told once, by its actor.
//! Each case lands a burst past the settle caps, which no door tells inline.

use super::*;
use wire::PlanEdit;

/// More files than a door's settle step tells inline.
const BURST: usize = SETTLE_MAX_MOVERS + 4;

/// Rewrite `a.md` and bear [`BURST`] files behind the engine, and let a
/// reader take them into the memo. Returns the root it saw.
fn land_burst(world: &mut World) -> Root {
    let version = world.files["a.md"] + 1;
    std::fs::write(world.root.0.join("a.md"), body("a.md", version)).unwrap();
    world.files.insert("a.md".to_owned(), version);
    std::fs::create_dir_all(world.root.0.join("burst")).unwrap();
    for i in 0..BURST {
        let rel = format!("burst/n{i:02}.md");
        std::fs::write(world.root.0.join(&rel), body(&rel, 0)).unwrap();
    }
    read(world)
}

/// A reader's observation of the disk.
fn read(world: &World) -> Root {
    let cache = world.registry.domain_cache(&world.root.0);
    observe(&world.registry, &world.root, &cache)
}

fn disk(world: &World) -> Root {
    Root(fs::domain_snapshot(&world.root).unwrap().1.0)
}

/// Run one detect cycle, with `meanwhile` between its unlocked stage and the
/// flock.
fn cycle_with(world: &World, meanwhile: impl FnOnce()) -> bool {
    cycle_past(world, &world.ring.pause_after_stage, meanwhile)
}

/// Run one detect cycle, with `meanwhile` while it is parked on `gate`.
fn cycle_past(world: &World, gate: &Mutex<Option<PauseGate>>, meanwhile: impl FnOnce()) -> bool {
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *gate.lock().unwrap() = Some((announce, resumed));
    let (ring, root, registry) = (&world.ring, &world.root, &world.registry);
    std::thread::scope(|scope| {
        let cycle = scope.spawn(move || ring.cycle_now(root, registry).unwrap());
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        meanwhile();
        resume.send(()).unwrap();
        cycle.join().unwrap()
    })
}

/// What a subscriber acked at `(root, seq)` receives, printed under
/// `--nocapture`. The frames must be one chain that starts at `root`.
fn receive(world: &World, case: &str, root: &Root, seq: u64) -> Vec<DeltaFrame> {
    let frames = world.ring.frames_after(seq);
    let short = |root: &Root| root.0.chars().rev().take(6).collect::<String>();
    eprintln!("-- {case}: acked at {} seq {seq}", short(root));
    for frame in &frames {
        let delta = &frame.delta;
        eprintln!(
            "   seq {} {} -> {} actor {} files {} a.md {:?} intents {}",
            delta.seq,
            short(&delta.root_before),
            short(&delta.root_after),
            delta.actor.as_deref().unwrap_or("-"),
            delta.files.len(),
            delta
                .files
                .iter()
                .find(|file| file.path.0 == "a.md")
                .map(|file| file.file_rev_after.as_ref().map(|rev| rev.0.as_str())),
            intents(std::slice::from_ref(frame)),
        );
    }
    eprintln!("   disk at {}", short(&disk(world)));
    let mut at = root;
    for frame in &frames {
        assert_eq!(&frame.delta.root_before, at, "{case}: a broken chain");
        at = &frame.delta.root_after;
    }
    assert_eq!(at, &disk(world), "{case}: the last frame is not the disk");
    frames
}

/// The rows that name `rel`, as `(actor, file_rev_after)`.
fn rows(frames: &[DeltaFrame], rel: &str) -> Vec<(Option<String>, Option<String>)> {
    frames
        .iter()
        .flat_map(|frame| {
            let actor = frame.delta.actor.clone();
            frame
                .delta
                .files
                .iter()
                .filter(|file| file.path.0 == rel)
                .map(move |file| {
                    let rev = file.file_rev_after.as_ref().map(|rev| rev.0.clone());
                    (actor.clone(), rev)
                })
        })
        .collect()
}

fn rev_on_disk(world: &World, rel: &str) -> String {
    let doc = fs::load(&world.root, Path::new(rel)).unwrap();
    doc.root.node_rev.0
}

/// How many intents the armed hooks put on `frames`.
fn intents(frames: &[DeltaFrame]) -> usize {
    let envelopes = frames.iter().flat_map(|frame| &frame.effects);
    envelopes.map(|envelope| envelope.intents.len()).sum()
}

fn alice() -> String {
    "alice".to_owned()
}

#[test]
fn a_door_commit_while_the_detector_stages_is_told_after_the_burst() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    let version = world.files["a.md"];
    let burst_rev = rev_on_disk(&world, "a.md");
    cycle_with(&world, || world.put_at("a.md", version).unwrap());
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "door while staging", &root, seq);
    assert_eq!(
        rows(&frames, "a.md"),
        [
            (None, Some(burst_rev)),
            (Some(alice()), Some(rev_on_disk(&world, "a.md"))),
        ],
        "the burst's rev first, the door's last"
    );
}

#[test]
fn a_door_commit_past_an_untold_burst_is_told_once() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    world.put("a.md").unwrap();
    world.put("notes/b.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "door before the detector looks", &root, seq);
    assert_eq!(
        rows(&frames, "notes/b.md"),
        [(Some(alice()), Some(rev_on_disk(&world, "notes/b.md")))]
    );
    let told = rows(&frames, "a.md");
    assert_eq!(told.len(), 2, "the burst's change and the door's: {told:?}");
    assert_eq!(told[1], (Some(alice()), Some(rev_on_disk(&world, "a.md"))));
}

#[test]
fn a_subscriber_acked_behind_a_doors_frame_receives_it() {
    let mut world = World::new(false);
    land_burst(&mut world);
    cycle_with(&world, || world.put_at("notes/b.md", 0).unwrap());
    // A writer holds the flock, so the subscribe cannot move the baseline.
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    drop(flock);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    receive(&world, "subscribed after the race", &root, seq);
}

#[test]
fn an_outside_revert_of_a_told_commit_is_told() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    cycle_with(&world, || world.put_at("notes/b.md", 0).unwrap());
    std::fs::write(world.root.0.join("notes/b.md"), body("notes/b.md", 0)).unwrap();
    read(&world);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "outside revert", &root, seq);
    assert_eq!(
        rows(&frames, "notes/b.md").last().unwrap(),
        &(None, Some(rev_on_disk(&world, "notes/b.md")))
    );
}

#[test]
fn an_outside_edit_right_after_the_race_does_not_retell_the_door() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    cycle_with(&world, || world.put_at("notes/b.md", 0).unwrap());
    std::fs::write(world.root.0.join("notes/c.md"), body("notes/c.md", 1)).unwrap();
    read(&world);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "outside edit after the race", &root, seq);
    assert_eq!(rows(&frames, "notes/b.md").len(), 1);
}

/// The tree returns to the state a door's commit left, by an outside hand:
/// the door's old frame spans the same two roots and is no telling of it.
#[test]
fn an_outside_way_there_and_back_while_staging_is_told() {
    let world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    let rel = "notes/b.md";
    let outside = |version| {
        std::fs::write(world.root.0.join(rel), body(rel, version)).unwrap();
        read(&world)
    };
    world.put_at(rel, 0).unwrap();
    let there = disk(&world);
    outside(0);
    cycle_with(&world, || assert_eq!(outside(1), there));
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    receive(&world, "there and back", &root, seq);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    outside(0);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "and back once more", &root, seq);
    assert_eq!(rows(&frames, rel).len(), 1);
}

/// An outside edit lands inside every stage of one cycle.
#[test]
fn a_burst_is_told_while_outside_edits_keep_coming() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    let edit = |version| {
        std::fs::write(world.root.0.join("notes/c.md"), body("notes/c.md", version)).unwrap();
        read(&world);
    };
    let arm = || {
        let (announce, announced) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        *world.ring.pause_after_stage.lock().unwrap() = Some((announce, resumed));
        (announced, resume)
    };
    let (ring, at, registry) = (&world.ring, &world.root, &world.registry);
    std::thread::scope(|scope| {
        let first = arm();
        let cycle = scope.spawn(move || ring.cycle_now(at, registry).unwrap());
        first.0.recv_timeout(Duration::from_secs(10)).unwrap();
        edit(1);
        let second = arm();
        first.1.send(()).unwrap();
        second.0.recv_timeout(Duration::from_secs(10)).unwrap();
        edit(2);
        second.1.send(()).unwrap();
        cycle.join().unwrap();
    });
    assert!(
        !world.ring.frames_after(seq).is_empty(),
        "the burst waits for the edits to stop"
    );
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    receive(&world, "edits keep coming", &root, seq);
}

#[test]
fn an_outside_change_behind_a_burst_keeps_its_place() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    world.put("notes/b.md").unwrap();
    std::fs::write(world.root.0.join("notes/c.md"), body("notes/c.md", 1)).unwrap();
    world.files.insert("notes/c.md".to_owned(), 1);
    read(&world);
    world.put("notes/c.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "burst, door, edit, door", &root, seq);
    let actors: Vec<_> = frames.iter().map(|f| f.delta.actor.clone()).collect();
    assert_eq!(actors, [None, Some(alice()), None, Some(alice())]);
    assert_eq!(rows(&frames, "notes/b.md").len(), 1);
}

#[test]
fn a_burst_taken_back_leaves_no_later_door_untold() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    let before = world.files["a.md"];
    land_burst(&mut world);
    let cache = world.registry.domain_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    plane.chain_head().unwrap();
    drop(plane);
    std::fs::remove_dir_all(world.root.0.join("burst")).unwrap();
    std::fs::write(world.root.0.join("a.md"), body("a.md", before)).unwrap();
    world.files.insert("a.md".to_owned(), before);
    read(&world);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    std::fs::write(world.root.0.join("notes/c.md"), body("notes/c.md", 1)).unwrap();
    read(&world);
    world.put("notes/b.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "burst taken back", &root, seq);
    assert_eq!(rows(&frames, "notes/b.md").len(), 1);
}

const HOOK_PAGE: &str = r#"---
tags: [type/rule, rules/hook]
id: task.review-notify
kind: hook
severity: info
paths: ["tasks/*.md"]
caps:  [proto.send]
budget: { steps: 10000, mem: 4194304 }
how:
  route: { info: channel-review }
---

```starlark
def on_change(event):
    for delta in event.changes:
        if delta.kind == "frontmatter" and delta.key == "status" and delta.new == "review":
            return intent(
                action = "notify",
                target = event.facts.fm.get("reviewer"),
                severity = "info",
                payload = "task moved to review",
                receipt = receipt_addr(event.file, event.fingerprint_after),
            )
```
"#;

fn card(status: &str) -> String {
    format!("---\ntype: task\nstatus: {status}\nreviewer: e4201e72\n---\n\n# Task\n")
}

/// Arm [`HOOK_PAGE`] in `world` beside two task cards in `todo`.
fn arm_hook(world: &World) {
    use policy::armed::{ArmRequest, ArmRoot, Mode};
    use policy::{PageRef, RuleId, RuleIndex, ScopeLayer, page_rev};
    let index = RuleIndex::discover([PageRef {
        layer: ScopeLayer::Workspace,
        page: "review-notify.md",
        bytes: HOOK_PAGE,
    }]);
    let artifact = policy::armed::arm(
        &index,
        &ArmRoot::parse(".").unwrap(),
        [ArmRequest {
            id: RuleId::parse("task.review-notify").unwrap(),
            mode: Mode::Armed,
            attested_rev: page_rev(HOOK_PAGE),
        }],
        &BTreeMap::from([("review-notify.md".to_owned(), HOOK_PAGE.to_owned())]),
        policy::CheckLimits::default(),
    )
    .unwrap();
    for (rel, text) in [
        ("review-notify.md", HOOK_PAGE),
        ("tasks/ours.md", &card("todo")),
        ("tasks/theirs.md", &card("todo")),
        (policy::armed::ARMED_RULES_PATH, &artifact.render()),
        (fs::domain::ATTESTED_MARKER_PATH, ""),
    ] {
        let path = world.root.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Set one frontmatter key through a write door.
fn set_key(world: &World, path: &str, key: &str, value: &str) {
    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(path.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: vec![PlanEdit::SetProperty {
            key: key.to_owned(),
            value: value.to_owned(),
            rev: None,
        }],
        pin: None,
        fields: BTreeMap::default(),
    };
    world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &args, &[], Some(supplied))
        })
        .unwrap();
}

/// Hooks run on outside changes alone (wire-contract § A.2). The burst moves
/// one card to `review`; a door then moves the other there, and writes a key of
/// the outsider's card too.
#[test]
fn the_armed_hooks_run_on_the_burst_and_not_on_the_doors_write() {
    for staging in [false, true] {
        let mut world = World::new(false);
        arm_hook(&world);
        world.fresh_ring();
        let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
        std::fs::write(world.root.0.join("tasks/theirs.md"), card("review")).unwrap();
        land_burst(&mut world);
        let doors = || {
            set_key(&world, "tasks/ours.md", "status", "review");
            set_key(&world, "tasks/theirs.md", "owner", "alice");
        };
        if staging {
            cycle_with(&world, doors);
        } else {
            doors();
        }
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let case = format!("armed hook, detector staging {staging}");
        let frames = receive(&world, &case, &root, seq);
        let by_actor: Vec<_> = frames
            .iter()
            .map(|frame| {
                let actor = frame.delta.actor.clone();
                (actor, intents(std::slice::from_ref(frame)))
            })
            .collect();
        assert_eq!(
            by_actor,
            [(None, 1), (Some(alice()), 0), (Some(alice()), 0)],
            "{case}"
        );
    }
}

const THEIRS: &str = "tasks/theirs.md";

/// An armed world whose burst moved [`THEIRS`] to `review`, numbered by a door
/// that wrote another file. Returns where a subscriber was acked.
fn numbered_review(world: &mut World) -> (Root, u64) {
    arm_hook(world);
    world.fresh_ring();
    let acked = world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
    land_burst(world);
    world.put_at("notes/b.md", 0).unwrap();
    acked
}

/// Append a line to [`THEIRS`] behind the engine.
fn append_outside(world: &World, line: &str) {
    let path = world.root.0.join(THEIRS);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, format!("{text}\n{line}\n")).unwrap();
    read(world);
}

/// The burst moves a card to `review`, a door writes another key of it, and an
/// outside hand edits it again, all before the burst's frame is minted: the
/// card's move reaches the hook once, whether the last edit is still to be
/// numbered or a second door numbered it.
#[test]
fn a_hook_sees_the_change_under_a_commit_that_was_edited_again() {
    for second_door in [false, true] {
        let mut world = World::new(false);
        let (root, seq) = numbered_review(&mut world);
        set_key(&world, THEIRS, "owner", "alice");
        append_outside(&world, "Edited again.");
        if second_door {
            world.put_at("notes/c.md", 0).unwrap();
        }
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let case = format!("edited again, second door {second_door}");
        let frames = receive(&world, &case, &root, seq);
        assert_eq!(intents(&frames), 1, "{case}");
    }
}

/// A door commits the burst's file after the detector turned to the numbered
/// change and before it read that file.
#[test]
fn a_hook_sees_the_change_under_a_commit_made_during_the_mint() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    cycle_past(&world, &world.ring.pause_before_late_read, || {
        set_key(&world, THEIRS, "owner", "alice");
    });
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "commit during the mint", &root, seq);
    assert_eq!(intents(&frames), 1);
}

/// A door that renamed its file and has not recorded its frame: the mint waits
/// for the record instead of taking the bytes for an outside hand's.
#[test]
fn the_mint_waits_for_a_commit_between_its_rename_and_its_record() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    // A door's flock hold, with its file on disk and no frame yet.
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{numbered}\nMid-commit.\n")).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert!(
        world.ring.frames_after(seq).is_empty(),
        "minted while the commit had no frame"
    );
    std::fs::write(&path, numbered).unwrap();
    drop(flock);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "commit in flight", &root, seq);
    assert_eq!(intents(&frames), 1);
}

/// Two outside changes to one card, each numbered by a door while the detector
/// held the first one's bytes: the move to `review` reaches the hook once.
#[test]
fn a_hook_sees_one_of_two_numbered_changes_once() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
    land_burst(&mut world);
    cycle_with(&world, || {
        world.put_at("notes/b.md", 0).unwrap();
        append_outside(&world, "Edited again.");
        world.put_at("notes/c.md", 0).unwrap();
    });
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "two outside changes", &root, seq);
    assert_eq!(rows(&frames, THEIRS).len(), 2);
    assert_eq!(intents(&frames), 1);
}

/// A file the burst deleted and a door bore again while the burst's frame was
/// minted is told as deleted, then created.
#[test]
fn a_file_born_again_during_the_mint_is_told_deleted_first() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::remove_file(world.root.0.join("notes/c.md")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    let args = CreateArgs {
        id: None,
        path: wire::Path("notes/c.md".to_owned()),
        body: body("notes/c.md", 7),
        actor: Some(alice()),
        now: None,
        if_root: None,
        dry: false,
        fields: BTreeMap::default(),
        props: BTreeMap::default(),
    };
    cycle_past(&world, &world.ring.pause_before_late_read, || {
        world
            .door(|plane, supplied| {
                let sink = Some(plane as &dyn wire_serve::seq::SeqSink);
                wire_serve::write::create_with_cache(&world.root, sink, &args, &[], Some(supplied))
            })
            .unwrap();
    });
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "born again", &root, seq);
    let told: Vec<_> = frames
        .iter()
        .flat_map(|frame| &frame.delta.files)
        .filter(|file| file.path.0 == "notes/c.md")
        .map(|file| file.change)
        .collect();
    assert_eq!(told, [wire::FileChange::Deleted, wire::FileChange::Created]);
}

/// More commits than the ring retains pass while a burst waits for its frame.
/// A live subscriber still receives all of it, the burst first; with nobody
/// waiting the ring keeps its bound, and a reader from before has a gap.
#[test]
fn a_ring_full_of_commits_does_not_push_out_an_untold_burst() {
    for subscribed in [true, false] {
        let mut world = World::new(false);
        let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
        if !subscribed {
            world.unsubscribe();
        }
        land_burst(&mut world);
        let commits = wire_serve::ring::RING_BOUND + 10;
        for _ in 0..commits {
            world.put("notes/b.md").unwrap();
        }
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let received = world.ring.frames_for(seq);
        if subscribed {
            assert_eq!(received.unwrap().len(), commits + 1);
            let frames = receive(&world, "a full ring", &root, seq);
            assert_eq!(frames[0].delta.actor, None);
        } else {
            assert!(received.is_none(), "a gap served as a stream");
        }
    }
}

/// Past the ring's bound with a burst untold, one more commit lands between
/// the burst's frame and the subscriber's next read.
#[test]
fn a_told_burst_stays_until_its_subscriber_was_served() {
    let mut world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    land_burst(&mut world);
    for _ in 0..=wire_serve::ring::RING_BOUND {
        world.put("notes/b.md").unwrap();
    }
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    world.put("notes/b.md").unwrap();
    assert!(world.ring.frames_for(seq).is_some(), "a gap");
    receive(&world, "one commit before the read", &root, seq);
}

/// The burst's frame cannot be minted while a writer holds the flock, and its
/// card is edited outside once more before the next cycle. Only another file
/// of the burst was overtaken (by an outside edit) when the first cycle gave up.
#[test]
fn a_hook_sees_the_change_after_a_cycle_that_gave_up() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let next_v = world.files["a.md"] + 1;
    std::fs::write(world.root.0.join("a.md"), body("a.md", next_v)).unwrap();
    world.files.insert("a.md".to_owned(), next_v);
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert!(world.ring.frames_after(seq).is_empty(), "minted");
    drop(flock);
    append_outside(&world, "Edited again.");
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "a cycle that gave up", &root, seq);
    assert_eq!(intents(&frames), 1);
}

/// Doors write over the burst's card and put its bytes back, and an outside
/// hand edits it before the burst's frame is minted.
#[test]
fn a_hook_sees_the_change_whose_bytes_a_door_put_back() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let numbered = std::fs::read_to_string(world.root.0.join(THEIRS)).unwrap();
    set_key(&world, THEIRS, "reviewer", "alice");
    set_key(&world, THEIRS, "reviewer", "e4201e72");
    let back = std::fs::read_to_string(world.root.0.join(THEIRS)).unwrap();
    assert_eq!(back, numbered);
    append_outside(&world, "Edited again.");
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "bytes put back", &root, seq);
    assert_eq!(intents(&frames), 1);
}

/// Three outside changes to one card, the third numbered while the detector
/// works through the first two: the move to `review` reaches the hook once.
#[test]
fn a_hook_sees_one_of_three_numbered_changes_once() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
    land_burst(&mut world);
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    cycle_with(&world, || {
        world.put_at("notes/b.md", 0).unwrap();
        append_outside(&world, "Second.");
        world.put_at("notes/c.md", 0).unwrap();
        // A writer on the flock ends the drain after the first change.
        let flock = fs::WriteLock::acquire(&world.root).unwrap();
        std::fs::write(
            world.root.0.join(THEIRS),
            format!("{}\nSecond.\n\nThird.\n", card("review")),
        )
        .unwrap();
        std::thread::spawn(move || {
            let _ = announce.send(());
            let _: Result<(), _> = resumed.recv();
            drop(flock);
        });
    });
    announced.recv_timeout(Duration::from_secs(10)).unwrap();
    resume.send(()).unwrap();
    let flock = fs::WriteLock::acquire_within(&world.root, Duration::from_secs(10));
    drop(flock.unwrap());
    read(&world);
    world.put_at("notes/b.md", 1).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "three outside changes", &root, seq);
    assert_eq!(rows(&frames, THEIRS).len(), 3);
    assert_eq!(intents(&frames), 1);
}

/// The burst moves the card to `review`, a door puts its old bytes back, and an
/// outside hand moves it to `review` again: two moves, and the hook sees both.
#[test]
fn a_hook_sees_the_second_move_after_a_door_undid_the_first() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
    land_burst(&mut world);
    cycle_with(&world, || {
        set_key(&world, THEIRS, "status", "todo");
        let back = std::fs::read_to_string(world.root.0.join(THEIRS)).unwrap();
        assert_eq!(back, card("todo"));
        std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
        append_outside(&world, "Once more.");
        world.put_at("notes/c.md", 0).unwrap();
    });
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "undone and moved again", &root, seq);
    let by_actor: Vec<_> = frames
        .iter()
        .filter(|frame| frame.delta.files.iter().any(|file| file.path.0 == THEIRS))
        .map(|frame| {
            let actor = frame.delta.actor.clone();
            (actor, intents(std::slice::from_ref(frame)))
        })
        .collect();
    assert_eq!(by_actor, [(None, 1), (Some(alice()), 0), (None, 1)]);
}

/// The ring keeps what the slowest of its subscriptions was not served, and is
/// back at its bound once that one caught up or left.
#[test]
fn the_ring_keeps_what_the_slowest_subscription_was_not_served() {
    let world = World::new(false);
    let ring = Arc::new(WorkspaceRing::new(&world.root));
    let push = |count: usize| {
        for _ in 0..count {
            let seq = ring.state().ring.allocate_seq();
            let at = |seq: u64| Root(format!("b3:{seq:064x}"));
            let (before, after) = (at(seq - 1), at(seq));
            let frame =
                wire_serve::write::assemble_delta(seq, before, after, None, None, Vec::new());
            ring.advance(frame);
        }
    };
    let bound = wire_serve::ring::RING_BOUND;
    let (slow, fast) = (ring.subscribe(), ring.subscribe());
    push(bound + 20);
    slow.served(5);
    fast.served(ring.seq());
    push(1);
    assert!(ring.frames_for(5).is_some());
    assert!(ring.frames_for(4).is_none());
    drop(slow);
    push(1);
    assert_eq!(
        ring.state().ring.oldest_seq(),
        Some(ring.seq() + 1 - bound as u64)
    );
}

/// An outside change, its outside undo, then a door's own move on the same
/// card, before either outside frame is minted: no hook runs on the commit.
#[test]
fn a_hook_does_not_see_a_commit_over_an_undone_outside_change() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, format!("{}\nOutside.\n", card("todo"))).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, card("todo")).unwrap();
    read(&world);
    world.put_at("notes/c.md", 0).unwrap();
    set_key(&world, THEIRS, "status", "review");
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "commit over an undo", &root, seq);
    assert_eq!(intents(&frames), 0);
}

/// The burst's card is empty while its frame is minted, as in the middle of a
/// save in place, and has the same bytes again before anyone observed the gap:
/// the hook sees its move, and its row carries the rev.
#[test]
fn a_hook_sees_a_change_that_was_off_the_disk_during_the_mint() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    world.ring.drain(&world.root, None, false);
    assert!(world.ring.frames_after(seq).is_empty(), "minted too early");
    std::fs::write(&path, numbered).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "back before the drain ended", &root, seq);
    assert_eq!(intents(&frames), 1);
    let told = rows(&frames, THEIRS);
    assert_eq!(told, [(None, Some(rev_on_disk(&world, THEIRS)))]);
}

/// A card that stays off the disk with no event of it holds the frames back
/// for a bounded number of cycles.
#[test]
fn a_file_that_stays_off_the_disk_holds_the_frames_back_for_a_while_only() {
    let mut world = World::new(false);
    let (_, seq) = numbered_review(&mut world);
    std::fs::write(world.root.0.join(THEIRS), "").unwrap();
    for _ in 0..LATE_WAITS {
        world.ring.drain(&world.root, None, false);
        assert!(
            world.ring.frames_after(seq).is_empty(),
            "held back while off disk"
        );
    }
    world.ring.drain(&world.root, None, false);
    assert_eq!(world.ring.frames_after(seq).len(), 2);
}

/// The off-disk re-read runs after `.meridian/write.lock` is dropped and
/// catches returning bytes on the same drain.
#[test]
fn a_late_re_read_runs_off_the_write_lock_and_catches_returning_bytes() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_read_again.lock().unwrap() = Some((announce, resumed));
    let (ring, ws_root) = (&world.ring, &world.root);
    let (free, drained) = std::thread::scope(|scope| {
        let handle = scope.spawn(move || ring.drain(ws_root, None, false));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        let lock = fs::WriteLock::acquire(&world.root);
        let free = lock.is_ok();
        drop(lock);
        std::fs::write(&path, &numbered).unwrap();
        resume.send(()).unwrap();
        (free, handle.join().unwrap())
    });
    assert!(free, "read_again must not hold .meridian/write.lock");
    assert!(drained, "returning bytes mint on the same drain");
    let frames = receive(&world, "re-read off write.lock", &root, seq);
    assert_eq!(intents(&frames), 1);
    let told = rows(&frames, THEIRS);
    assert_eq!(told, [(None, Some(rev_on_disk(&world, THEIRS)))]);
}

/// A cycle that calls `drain` more than once counts at most one wait against
/// an off-disk hole.
#[test]
fn a_cycle_with_other_outside_edits_spends_at_most_one_wait_per_cycle() {
    let mut world = World::new(false);
    let (_, seq) = numbered_review(&mut world);
    std::fs::write(world.root.0.join(THEIRS), "").unwrap();
    for round in 1..=LATE_WAITS {
        let mut waited = None;
        for _ in 0..3 {
            world
                .ring
                .drain_counted(&world.root, None, false, Some(&mut waited));
        }
        assert!(
            world.ring.frames_after(seq).is_empty(),
            "cycle {round} of {LATE_WAITS} must keep the off-disk hole open"
        );
    }
    let mut waited = None;
    world
        .ring
        .drain_counted(&world.root, None, false, Some(&mut waited));
    assert_eq!(world.ring.frames_after(seq).len(), 2);
}

/// Row E / Row D: a burst changes `THEIRS` without moving `status` to
/// `review`, and a write door commits `status: review` over it before the
/// burst is drained. Because the door hands its pre-commit bytes to the open
/// hole before renaming, the burst's late mint uses its own bytes (carrying
/// its rev, needing no flock wait) and the armed hook does NOT fire on the
/// door's own edit as an external event.
#[test]
fn a_door_commit_hands_pre_commit_bytes_so_hook_does_not_fire_on_door_edit() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, format!("{}\nOutside note.\n", card("todo"))).unwrap();
    land_burst(&mut world);
    let burst_rev = rev_on_disk(&world, THEIRS);
    // Door settles the burst as an open hole, then changes status to `review`.
    set_key(&world, THEIRS, "status", "review");
    // Hold the flock while draining: Row D/E needs no flock for committed bytes!
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    world.ring.drain(&world.root, None, false);
    drop(flock);
    let frames = receive(&world, "row E pre-commit handoff", &root, seq);
    assert_eq!(frames.len(), 2, "burst frame + door commit frame");
    assert!(
        frames[0].effects.is_empty(),
        "external burst frame must NOT fire armed hook on the door's status edit: {:?}",
        frames[0].effects
    );
    let told = rows(&frames, THEIRS);
    assert_eq!(
        told[0],
        (None, Some(burst_rev)),
        "burst frame carries its own pre-commit rev"
    );
}

/// R1 row 1: a numbered change whose bytes stay off disk past `LATE_WAITS`
/// mints without running the armed hook, recording hook debt. When its bytes
/// return to disk before the lagging absorb, the debt settles and the hook
/// fires once on a contiguous chain.
#[test]
fn a_hook_debt_settles_when_returning_bytes_are_absorbed_past_late_waits() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    let before_return = world.ring.frames_after(seq);
    assert_eq!(before_return.len(), 2, "burst + door frames minted");
    assert_eq!(intents(&before_return), 0);
    assert!(
        world.ring.has_debt(),
        "unfed path must be tracked as hook debt"
    );
    // Bytes return to disk; next drain absorbs lagging body and settles debt.
    std::fs::write(&path, numbered).unwrap();
    world.ring.drain(&world.root, None, false);
    assert!(!world.ring.has_debt(), "debt cleared after settlement");
    let frames = receive(&world, "settled on lagging absorb", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "hook must fire once when returning bytes settle the debt"
    );
}

/// R1 row 2: a numbered change overtaken by an unnumbered outside edit mints
/// late without running the armed hook (recording hook debt); a write door
/// then commits over that file without observing the outside edit in the memo.
/// The commit settles the debt against the door's pre-commit bytes so the hook
/// runs once on the outside change.
#[test]
fn a_hook_debt_settles_at_a_commit_over_an_unnumbered_outside_edit() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    // Unnumbered outside edit overtakes `THEIRS` (do NOT call `read(&world)`).
    std::fs::write(&path, format!("{}\nSecond outside edit.\n", card("review"))).unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert_eq!(
        intents(&world.ring.frames_after(seq)),
        0,
        "overtaken burst minted without hook"
    );
    assert!(
        world.ring.has_debt(),
        "overtaken burst recorded as hook debt"
    );
    // Write door commits over `THEIRS` using chain_head (memo never saw the
    // second outside edit, so no Step 2 is numbered).
    set_key(&world, THEIRS, "owner", "alice");
    assert!(!world.ring.has_debt(), "debt cleared at commit");
    let frames = receive(&world, "debt settled at commit", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "external hook must settle on the commit's pre-commit bytes"
    );
}

/// R1 row 3 & R9 row 5: a commit puts the original `todo` body back after a
/// burst moved it to `review`, then a later outside change moves it to
/// `review` again; `rebase` decides provenance by body version, so the second
/// move to `review` is not swallowed.
#[test]
fn rebase_does_not_misattribute_a_commit_that_restores_old_bytes() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    // Commit restores the original `todo` status (same digest as before burst).
    set_key(&world, THEIRS, "status", "todo");
    // Outside edit moves `THEIRS` back to `review` and a second door numbers it.
    std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
    read(&world);
    world.put_at("notes/c.md", 0).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "restored old digest then moved again", &root, seq);
    assert_eq!(
        intents(&frames),
        2,
        "both outside moves to review must reach the armed hook"
    );
}

/// Row B / R1 row 5: when one file is mid-write during both rounds of `cycle`,
/// the second round still proceeds to the flock with nothing staged and
/// `settle_on` numbers what the memo holds instead of withholding the entire
/// burst until a pause or a door commit.
#[test]
fn a_continuously_rewritten_file_does_not_withhold_a_burst_past_two_rounds() {
    let world = World::new(false);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    // Write a mover whose disk bytes are already ahead of what the memo observed,
    // so `stage` returns `Ok(None)` (mid-write) on every round.
    std::fs::write(world.root.0.join("notes/b.md"), body("notes/b.md", 1)).unwrap();
    std::fs::write(world.root.0.join("notes/c.md"), body("notes/c.md", 1)).unwrap();
    read(&world);
    let stop = AtomicBool::new(false);
    let b_path = world.root.0.join("notes/b.md");
    let (ring, ws_root, registry) = (&world.ring, &world.root, &world.registry);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut n = 2u32;
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::write(&b_path, body("notes/b.md", n));
                n = n.wrapping_add(1);
                std::thread::yield_now();
            }
        });
        std::thread::sleep(Duration::from_millis(5));
        let _ = ring.cycle_now(ws_root, registry).unwrap();
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    });
    // Drain any open hole numbered by the second round, then reconcile final disk.
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "row B continuously rewritten", &root, seq);
    assert!(
        !rows(&frames, "notes/c.md").is_empty(),
        "sibling change must be told rather than withheld"
    );
}

/// Row C: a primed ring with nobody reading (`read_through` is `None`) skips
/// keeping open places on `settle_on` / `settle_on_moved`, advances the watch
/// root, and marks the numbering evicted so resumes from before it answer
/// `OutsideHistory`.
#[test]
fn an_unsubscribed_primed_ring_evicts_instead_of_keeping_open_holes() {
    let mut world = World::new(false);
    let (_, seq0) = world.ring.prime(&world.root, &world.registry).unwrap();
    let instance = world.ring.instance();
    world.unsubscribe();
    land_burst(&mut world);
    world.put("notes/b.md").unwrap();
    assert!(
        !world.ring.has_untold(),
        "unsubscribed ring must not keep open holes"
    );
    assert!(
        world.ring.state().holes.is_empty(),
        "holes deque must stay empty with nobody reading"
    );
    assert_eq!(
        world.ring.can_anchor(&wire_serve::ring::Cursor {
            tree_instance: instance,
            seq: seq0,
        }),
        wire_serve::ring::Anchor::OutsideHistory,
        "resume from before evicted burst must answer OutsideHistory"
    );
}

/// Row A: a floor cycle (`force_floor = true`) drains open holes during its
/// unlocked passes (between `backstop` and `door_observation` and after
/// `door_observation`) even when `door_observation` finds a quiet disk.
#[test]
fn floor_cycle_drains_open_holes_during_backstop_pass() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    assert!(world.ring.has_untold(), "open hole waiting before cycle");
    assert!(
        world.ring.cycle_now(&world.root, &world.registry).unwrap(),
        "floor cycle must drain the open hole"
    );
    assert!(!world.ring.has_untold(), "open hole drained by floor cycle");
    let frames = receive(&world, "row A floor cycle drain", &root, seq);
    assert_eq!(intents(&frames), 1);
}

/// R9 row 11 / R1 row 4: settling a second change behind an open hole builds
/// and reserves in one `ring.state` hold so a concurrent drain cannot fill the
/// first hole between build and reserve without rebasing the second step.
#[test]
fn settle_behind_an_open_hole_does_not_fire_a_hook_twice() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    // Park drain right before late read of hole 1; while hole 1 is open, edit
    // THEIRS again (still `review`) and have a door settle hole 2 behind it.
    append_outside(&world, "Follow-up edit.");
    cycle_past(&world, &world.ring.pause_before_late_read, || {
        world.put_at("notes/c.md", 0).unwrap();
    });
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "settle behind open hole", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "second step behind an open hole must rebase cleanly and never double-fire"
    );
}

/// PR #657 review P0: unlocked `drain_counted` settling hook debt must hold
/// `.meridian/write.lock` before calling `allocate_seq` + `advance`, so it
/// never pushes a seq past a concurrent write door's `allocate -> record`
/// window or moves `ring.seq()` backwards.
#[test]
fn drain_debt_settlement_does_not_race_write_door_allocate_record() {
    let mut world = World::new(false);
    let (_root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "unfed path tracked as hook debt");
    // Bytes return to disk so lagging absorb would emit a debt frame.
    std::fs::write(&path, &numbered).unwrap();
    // Simulate a write door holding `.meridian/write.lock` between `allocate`
    // and `record`: unlocked `drain` must NOT allocate or advance past it.
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    let tip = world.ring.state().watch.root().unwrap().clone();
    let door_seq = wire_serve::seq::SeqSink::allocate(&*world.ring, &tip, &tip, &[]);
    world.ring.drain(&world.root, None, false);
    assert_eq!(
        world.ring.frames_after(seq).len(),
        2,
        "unlocked drain must not advance ring with a debt frame while write.lock is held"
    );
    assert!(
        world.ring.has_debt(),
        "debt must remain pending when write.lock is busy"
    );
    // Door finishes recording its frame at `door_seq`, then releases flock.
    let door_frame = wire_serve::write::assemble_delta(
        door_seq,
        tip.clone(),
        tip,
        Some(alice()),
        None,
        Vec::new(),
    );
    world.ring.advance(door_frame);
    drop(flock);
    // Once unlocked, drain acquires write.lock and settles debt in monotonic order.
    world.ring.drain(&world.root, None, false);
    assert!(
        !world.ring.has_debt(),
        "debt cleared once write.lock is free"
    );
    let frames = world.ring.frames_after(seq);
    let seqs: Vec<u64> = frames.iter().map(|f| f.delta.seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "frame seqs must be strictly monotonic: {seqs:?}"
    );
    assert_eq!(intents(&frames), 1, "debt hook fires once after door frame");
}

/// PR #657 review P1 #1: `WorkspaceRing::record` must never fall back to the
/// door's post-commit `written_prepared` bytes when `pre_commit` lacks a debt
/// path (including when a hole fills into debt after `DoorPlane::pre_commit`
/// ran while `has_debt` was still false).
#[test]
fn commit_does_not_fire_external_hook_on_door_edit_via_debt_fallback() {
    use wire_serve::seq::SeqSink as _;

    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();
    let theirs = world.root.0.join(THEIRS);
    // Outside burst modifies `THEIRS` while keeping `status: todo` (no hook!).
    std::fs::write(&theirs, format!("{}\nOutside 1.\n", card("todo"))).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    assert!(world.ring.has_untold(), "hole 1 open");
    assert!(!world.ring.has_debt(), "no debt before hole 1 drains");

    // Unnumbered outside edit overtakes `THEIRS` (still `status: todo`).
    let pre_door = format!("{}\nOutside 2.\n", card("todo"));
    std::fs::write(&theirs, &pre_door).unwrap();

    // Door calls `pre_commit` while hole 1 is still open and `has_debt` is false.
    let cache = world.registry.domain_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    assert!(plane.needs_pre_commit());
    plane.pre_commit(&[(THEIRS, pre_door.as_bytes())]);

    // Hole 1 drains past `LATE_WAITS` while overtaken, recording `THEIRS` in debt.
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(
        world.ring.has_debt(),
        "hole 1 filled into debt after pre_commit"
    );

    // Door now commits `status: review` (its own edit!) over `THEIRS`.
    let door_body = card("review");
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(&theirs, &door_body).unwrap();
    let after_root = disk(&world);
    let commit_seq = plane.allocate(&before_root, &after_root, &[]);
    let frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(THEIRS.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, THEIRS))),
            nodes: Vec::new(),
        }],
    );
    {
        let mut memo = cache.lock().unwrap();
        let _ = memo.root(&world.root).unwrap();
        let publish = plane.prepare_commit_written(&mut memo, &[(THEIRS, &door_body)]);
        publish(&frame);
    }
    let frames = receive(&world, "P1 #1 TOCTOU + no written fallback", &root, seq);
    assert_eq!(
        intents(&frames),
        0,
        "external armed hook must NOT fire on the door's own status: review edit"
    );
}

/// PR #657 review P1 #2: when `watch::reserve` copies a debt path into a new
/// open hole's `step.held`, it must transfer ownership out of `watch.debt` so a
/// concurrent door commit does not fire the hook once and the hole drain again.
#[test]
fn reserved_hole_takes_ownership_of_debt_so_door_commit_does_not_double_fire() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    // Overtake hole 1 so `THEIRS` lands in `watch.debt` (before = todo).
    std::fs::write(&theirs, format!("{}\nSecond outside.\n", card("review"))).unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    // A second burst (> SETTLE_MAX_MOVERS, including `THEIRS`) is observed and reserved as Hole 2.
    std::fs::write(&theirs, format!("{}\nThird outside.\n", card("review"))).unwrap();
    std::fs::create_dir_all(world.root.0.join("burst2")).unwrap();
    for i in 0..BURST {
        let rel = format!("burst2/n{i:02}.md");
        std::fs::write(world.root.0.join(&rel), body(&rel, 0)).unwrap();
    }
    read(&world);
    world.put_at("notes/c.md", 0).unwrap();
    assert!(world.ring.has_untold(), "Hole 2 open on THEIRS");

    // Before Hole 2 drains, a write door commits over `THEIRS`.
    set_key(&world, THEIRS, "owner", "alice");
    // Now drain Hole 2.
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "P1 #2 reserved hole owns debt", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "armed hook must fire ONCE, not on both door commit and hole drain"
    );
}

/// PR #657 review P1 #3: when `!state.holes.is_empty()` causes `drain_counted`
/// to skip debt settlement, it must NOT call `watch.absorb(bodies)` on the
/// indebted path and strand `watch.debt` forever.
#[test]
fn drain_does_not_absorb_indebted_path_when_new_hole_skips_debt_settlement() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let path = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "unfed path tracked as hook debt");
    // Returning bytes are back on disk.
    std::fs::write(&path, &numbered).unwrap();

    // Park `drain` after `behind.read` and before `state_to_push()`; while
    // parked, open a new Hole on an unrelated burst so `!state.holes.is_empty()`.
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((announce, resumed));
    let ring = Arc::clone(&world.ring);
    let ws_root = world.root.clone();
    let mut opened_hole = false;
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || ring.drain(&ws_root, None, false));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::create_dir_all(world.root.0.join("burst2")).unwrap();
        for i in 0..BURST {
            let rel = format!("burst2/n{i:02}.md");
            std::fs::write(world.root.0.join(&rel), body(&rel, 0)).unwrap();
        }
        read(&world);
        world.put_at("notes/c.md", 0).unwrap();
        opened_hole = world.ring.has_untold();
        resume.send(()).unwrap();
        handle.join().unwrap();
    });
    assert!(opened_hole, "unrelated hole opened mid-drain");

    // Once the unrelated hole drains, the next drain must still settle THEIRS's
    // debt rather than finding `watch.behind` already cleared.
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    world.ring.drain(&world.root, None, false);
    assert!(!world.ring.has_debt(), "debt must settle, not be stranded");
    let frames = receive(&world, "P1 #3 debt not stranded by absorb", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "hook must fire once when debt settles after unrelated hole drains"
    );
}

/// PR #657 R2 P1 #1 (4/4): TOCTOU between `peek_record_debt` and
/// `state_to_push()` in `WorkspaceRing::record` — if `drain` fills an open hole
/// into `watch.debt` after `peek_record_debt`, `record` must re-check under
/// `state_to_push()`, evaluate against `pre_commit`, attach effects, and clear
/// debt before `follow_written` advances the baseline.
#[test]
fn r2_p1_1_record_rechecks_newly_surfaced_debt_under_state_lock() {
    use wire_serve::seq::SeqSink as _;

    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    // Overtake THEIRS with another outside edit (still `status: review`) so
    // draining Hole 1 past LATE_WAITS records THEIRS in `watch.debt`.
    let pre_door = format!("{}\nOvertaken outside.\n", card("review"));
    std::fs::write(&theirs, &pre_door).unwrap();

    // Door captures `pre_commit` while Hole 1 is still open and `has_debt` is false.
    let cache = world.registry.domain_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    assert!(plane.needs_pre_commit());
    plane.pre_commit(&[(THEIRS, pre_door.as_bytes())]);

    // Door writes its own edit over THEIRS and prepares to commit.
    let door_body = format!("{}\nDoor commit.\n", card("review"));
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(&theirs, &door_body).unwrap();
    let after_root = disk(&world);
    let commit_seq = plane.allocate(&before_root, &after_root, &[]);
    let frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(THEIRS.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, THEIRS))),
            nodes: Vec::new(),
        }],
    );

    // Park `record()` AFTER `peek_record_debt` (while Hole 1 is still open so
    // `peek_record_debt` saw zero debt) and BEFORE `state_to_push()`.
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_record_push.lock().unwrap() = Some((announce, resumed));

    std::thread::scope(|scope| {
        let door = scope.spawn(|| {
            let mut memo = cache.lock().unwrap();
            let _ = memo.root(&world.root).unwrap();
            let publish = plane.prepare_commit_written(&mut memo, &[(THEIRS, &door_body)]);
            drop(memo);
            publish(&frame);
        });
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        // While `record()` is parked, `drain` fills Hole 1 into `watch.debt`.
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(
            world.ring.has_debt(),
            "Hole 1 filled into watch.debt while record() was parked"
        );
        resume.send(()).unwrap();
        door.join().unwrap();
    });

    assert!(
        !world.ring.has_debt(),
        "record() must settle and clear newly surfaced watch.debt before follow_written"
    );
    let frames = receive(&world, "R2 P1 #1 record re-check debt", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "external armed hook for newly surfaced debt must fire once on record()"
    );
}

/// PR #657 R2 P1 #2 (2/4): symmetric race in `drain_counted` / `watch::fill` —
/// when `Late::mint` produces `unfed` while a concurrent door hands pre-commit
/// bytes to `hole.handed` and commits over the path before `watch::fill`,
/// `drain_counted` must re-check `hole.handed`/`hole.kept` under flock so the
/// hook fires and no stale debt is stranded after `follow_written`.
#[test]
fn r2_p1_2_drain_unfed_rechecks_hole_handed_after_door_commits_mid_drain() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();

    // Temporarily clear THEIRS on disk and advance `hole.waits` to `LATE_WAITS`
    // so the next drain runs `Late::mint` with `unfed = {THEIRS}`.
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_untold(), "Hole 1 still open at LATE_WAITS");

    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_hole_fill.lock().unwrap() = Some((announce, resumed));

    let ring = Arc::clone(&world.ring);
    let ws_root = world.root.clone();
    std::thread::scope(|scope| {
        let drainer = scope.spawn(move || ring.drain(&ws_root, None, false));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        // Restore THEIRS's numbered bytes and run a real write door over THEIRS:
        // it hands `numbered` to `hole.handed` and commits `owner: alice`.
        std::fs::write(&theirs, &numbered).unwrap();
        set_key(&world, THEIRS, "owner", "alice");
        resume.send(()).unwrap();
        drainer.join().unwrap();
    });

    assert!(
        !world.ring.has_debt(),
        "fill must not strand stale debt for a path already committed by a door"
    );
    let frames = receive(&world, "R2 P1 #2 drain unfed recheck handed", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "drain must recover hole.handed pre-commit bytes under flock and fire the hook once"
    );
}

/// PR #657 R2 P1 #3 (2/4): `StateGuard::drop` must publish `untold` and
/// `has_debt` in one atomic `Release` store so lock-free readers
/// (`needs_pre_commit` / `pre_commit`) never observe `(false, false)` across a
/// hole-to-debt handoff.
#[test]
fn r2_p1_3_state_flags_never_observe_false_false_during_hole_to_debt_transition() {
    use std::sync::atomic::AtomicBool;
    use wire_serve::seq::SeqSink as _;

    // World A has an open hole (untold=true, debt=false).
    let mut world_hole = World::new(false);
    let _ = numbered_review(&mut world_hole);
    assert!(world_hole.ring.has_untold() && !world_hole.ring.has_debt());

    // World B has pending debt (untold=false, debt=true).
    let mut world_debt = World::new(false);
    let _ = numbered_review(&mut world_debt);
    std::fs::write(world_debt.root.0.join(THEIRS), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world_debt.ring.drain(&world_debt.root, None, false);
    }
    assert!(!world_debt.ring.has_untold() && world_debt.ring.has_debt());

    let mut debt_watch = {
        let mut s = world_debt.ring.state();
        std::mem::replace(&mut s.watch, WatchState::new(&world_debt.root))
    };

    let done = AtomicBool::new(false);
    let saw_false_false = AtomicBool::new(false);
    let cache = world_hole.registry.domain_cache(&world_hole.root.0);
    let plane = DoorPlane::new(
        &world_hole.registry,
        &world_hole.root,
        &world_hole.ring,
        &cache,
    );

    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                if !plane.needs_pre_commit() {
                    saw_false_false.store(true, Ordering::Release);
                    break;
                }
            }
        });
        let mut saved_hole;
        for _ in 0..200_000 {
            if saw_false_false.load(Ordering::Acquire) {
                break;
            }
            // Transition (holes=1, debt=0) -> (holes=0, debt=1)
            {
                let mut state = world_hole.ring.state();
                saved_hole = state.holes.pop_front();
                std::mem::swap(&mut state.watch, &mut debt_watch);
            }
            // Transition (holes=0, debt=1) -> (holes=1, debt=0)
            {
                let mut state = world_hole.ring.state();
                state.holes.push_back(saved_hole.take().unwrap());
                std::mem::swap(&mut state.watch, &mut debt_watch);
            }
        }
        done.store(true, Ordering::Release);
        reader.join().unwrap();
    });

    assert!(
        !saw_false_false.load(Ordering::Acquire),
        "lock-free reader observed (untold=false, has_debt=false) during hole<->debt transition"
    );
}

/// PR #657 R2 P1 #4 (1/4): pre-handover flushes (`flush_detect`,
/// `flush_detect_prewalked`, `prepare_unvouchable_unquiesced`) must not
/// early-return when `has_debt()` is true and `baseline_at_memo` is true.
#[test]
fn r2_p1_4_pre_handover_flushes_do_not_skip_pending_debt() {
    for mode in [
        "flush_detect",
        "flush_detect_prewalked",
        "prepare_unvouchable",
    ] {
        let mut world = World::new(false);
        let (root, seq) = numbered_review(&mut world);
        let theirs = world.root.0.join(THEIRS);
        let numbered = std::fs::read_to_string(&theirs).unwrap();
        std::fs::write(&theirs, "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "{mode}: debt pending");
        // Restore returning bytes so `baseline_at_memo` is true and debt can settle.
        std::fs::write(&theirs, &numbered).unwrap();
        read(&world);

        // Hold `.meridian/write.lock` across the flush's initial unlocked
        // `drain(..., false)` so it cannot emit the debt frame unlocked, then
        // release the flock before `acquire_handover_write_lock` runs.
        let (announce, announced) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((announce, resumed));

        let ws_root = world.root.clone();
        let told = std::thread::scope(|scope| {
            let blocker = scope.spawn(move || {
                announced.recv_timeout(Duration::from_secs(10)).unwrap();
                let flock = fs::WriteLock::acquire(&ws_root).unwrap();
                resume.send(()).unwrap();
                std::thread::sleep(DETECT_CADENCE + Duration::from_millis(100));
                drop(flock);
            });
            let res = match mode {
                "flush_detect" => world
                    .ring
                    .flush_detect(&world.root, &world.registry, Duration::from_secs(10))
                    .unwrap(),
                "flush_detect_prewalked" => world
                    .ring
                    .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
                    .unwrap(),
                "prepare_unvouchable" => {
                    world
                        .ring
                        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                        .unwrap()
                        == UnquiescedPrep::Prepared
                }
                _ => unreachable!(),
            };
            blocker.join().unwrap();
            res
        });

        assert!(
            told,
            "{mode}: must settle pending debt under handover flock"
        );
        assert!(
            !world.ring.has_debt(),
            "{mode}: pending debt must be cleared before handover"
        );
        let frames = receive(&world, mode, &root, seq);
        assert_eq!(
            intents(&frames),
            1,
            "{mode}: debt hook must fire once before handover"
        );
    }
}

/// PR #657 R2 P1 #5a (3/4): `staged_matches_memo` must reject an off-lock
/// staged `Step` if `watch.debt` or `watch.body_ver` changed (e.g., `drain`
/// settled debt while `watch.root` stayed unchanged) so hooks never fire twice.
#[test]
fn r2_p1_5a_staged_matches_memo_rejects_stale_step_after_debt_settles() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    // Restore returning bytes and park `drain` right after `behind.read`
    // (before it acquires flock and settles debt).
    std::fs::write(&theirs, &numbered).unwrap();
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((announce, resumed));

    let ring = Arc::clone(&world.ring);
    let ws_root = world.root.clone();
    let cache = world.registry.domain_cache(&world.root.0);
    std::thread::scope(|scope| {
        let drainer = scope.spawn(move || ring.drain(&ws_root, None, false));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();

        // While `drain` is parked, another outside edit lands on THEIRS and is
        // observed into `cache`. Build `step` against the STILL-indebted watch.
        std::fs::write(&theirs, format!("{}\nLine 2.\n", card("review"))).unwrap();
        read(&world);
        let seen = memo_observation(&cache).unwrap();
        let step = world.ring.state().watch.step(&seen).unwrap();
        let expected = world
            .registry
            .require_published_cache_root(&world.root.0, &cache)
            .unwrap();
        assert!(
            world
                .ring
                .staged_matches_memo(&world.root, &world.registry, &cache, &expected, &step)
                .unwrap()
                .is_some(),
            "step matches before debt settles"
        );

        // Resume `drain`: it emits the debt frame (root -> root), clears
        // `watch.debt[THEIRS]`, and absorbs `numbered` into `watcher` while
        // `watch.root` stays unchanged.
        resume.send(()).unwrap();
        drainer.join().unwrap();

        assert!(!world.ring.has_debt(), "drain settled debt");
        assert!(
            world
                .ring
                .staged_matches_memo(&world.root, &world.registry, &cache, &expected, &step)
                .unwrap()
                .is_none(),
            "staged_matches_memo must reject stale step after watch.debt/body_ver changed"
        );
    });
}

/// PR #696 R1 P1 #1: handover paths (`flush_detect`, `flush_detect_prewalked`,
/// `prepare_unvouchable_unquiesced`, `flush_drain_only`) must gate on
/// `require_published_prime_root` BEFORE draining untold holes or hook debt so
/// a replaced root never reads `R2`'s disk bytes to settle `R1`'s debt.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r1_p1_1_refuses_before_draining_debt() {
    for mode in [
        "flush_detect",
        "flush_detect_prewalked",
        "prepare_unvouchable",
        "flush_drain_only",
    ] {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        let theirs = world.root.0.join(THEIRS);
        let numbered = std::fs::read_to_string(&theirs).unwrap();
        std::fs::write(&theirs, "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "{mode}: debt pending before replace");
        let seq_before = world.ring.seq();

        // Replace workspace root R1 -> R2 with returning bytes on disk;
        // suppress DELETE_SELF on Linux so passive root_lost stays false.
        if let Some(feed) = world.registry.live_feed(&world.root.0) {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            feed.set_drop_root_self(true);
        }
        let old_id = crate::feed::dir_identity(&world.root.0).unwrap();
        let moved = world.root.0.with_file_name("ws-replaced-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        assert_ne!(crate::feed::dir_identity(&world.root.0).unwrap(), old_id);
        let target = world.root.0.join(THEIRS);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, &numbered).unwrap();

        let err = match mode {
            "flush_detect" => world
                .ring
                .flush_detect(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err("flush_detect must refuse replaced root before draining debt"),
            "flush_detect_prewalked" => world
                .ring
                .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err(
                    "flush_detect_prewalked must refuse replaced root before draining debt",
                ),
            "prepare_unvouchable" => world
                .ring
                .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                .expect_err(
                    "prepare_unvouchable_unquiesced must refuse replaced root before draining debt",
                ),
            "flush_drain_only" => world
                .ring
                .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err("flush_drain_only must refuse replaced root before draining debt"),
            _ => unreachable!(),
        };
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{mode}: {err:?}");
        let frames = world.ring.frames_after(seq_before);
        assert!(
            frames.is_empty(),
            "{mode}: must not emit cross-root frames from R2 onto R1 ring"
        );
        assert_eq!(
            intents(&frames),
            0,
            "{mode}: must not fire R1 hooks off R2 disk bytes"
        );
        if mode == "prepare_unvouchable" {
            assert!(
                !world.ring.has_debt(),
                "prepare_unvouchable must honestly abandon dead R1 debt without draining R2 so retries do not wedge"
            );
            let prep2 = world
                .ring
                .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                .expect("direct retry of prepare_unvouchable_unquiesced must recover onto R2");
            assert_eq!(prep2, UnquiescedPrep::Prepared);
        } else if mode == "flush_drain_only" {
            assert!(
                !world.ring.has_debt(),
                "flush_drain_only must honestly abandon dead R1 debt under R2 flock without draining R2 so retries do not wedge"
            );
            let retry = world
                .ring
                .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
                .expect("retry of flush_drain_only after abandoning dead R1 debt must succeed");
            assert!(!retry, "abandoned dead R1 debt must emit nothing on retry");
        } else {
            assert!(
                world.ring.has_debt(),
                "{mode}: must not drain/clear R1 hook debt using R2 disk bytes"
            );
        }
    }
}

/// PR #696 R2 P1 #2 & P1 #3:
/// - P1 #2: mid-drain root replacement (parked at `pause_before_debt_absorb`
///   inside `drain_inner`) must be caught under `state_to_push` via
///   `&CheckedRoot`, refusing `WorkspaceBusy` without clearing debt or
///   emitting cross-root frames.
/// - P1 #3: `prepare_unvouchable_unquiesced` with pending debt on a replaced
///   root must retire the stale published cache before returning
///   `WorkspaceBusy` so subsequent succession retries do not wedge.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r2_p1_2_and_3_mid_drain_swap_and_retire_on_debt() {
    // Part A (R2 P1 #2): root replaced mid-drain while parked at
    // `pause_before_debt_absorb` inside `drain_inner`.
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "debt pending before mid-drain swap");
    std::fs::write(&theirs, &numbered).unwrap();
    read(&world);
    let seq_before = world.ring.seq();
    if let Some(feed) = world.registry.live_feed(&world.root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }

    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((announce, resumed));

    let res = std::thread::scope(|s| {
        let ring_ref = &world.ring;
        let reg_ref = &world.registry;
        let ws_ref = &world.root;
        let handle = s.spawn(move || {
            ring_ref.flush_detect_prewalked(ws_ref, reg_ref, Duration::from_secs(5))
        });
        announced
            .recv_timeout(Duration::from_secs(10))
            .expect("drain_inner parked at pause_before_debt_absorb");

        let old_id = crate::feed::dir_identity(&world.root.0).unwrap();
        let moved = world.root.0.with_file_name("ws-mid-drain-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        assert_ne!(crate::feed::dir_identity(&world.root.0).unwrap(), old_id);
        let target = world.root.0.join(THEIRS);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, &numbered).unwrap();

        resume.send(()).unwrap();
        handle.join().unwrap()
    });

    let err = res.expect_err("mid-drain root swap must refuse WorkspaceBusy");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        world.ring.has_debt(),
        "mid-drain root swap must not clear R1 debt under state_to_push"
    );
    assert!(
        world.ring.frames_after(seq_before).is_empty(),
        "mid-drain root swap must not emit frames onto R1 ring"
    );

    // Part B (R2 P1 #3): prepare_unvouchable_unquiesced with pending debt on
    // replaced root must retire the stale cache before returning WorkspaceBusy.
    let mut world_b = World::new(false);
    let _ = numbered_review(&mut world_b);
    let theirs_b = world_b.root.0.join(THEIRS);
    let numbered_b = std::fs::read_to_string(&theirs_b).unwrap();
    std::fs::write(&theirs_b, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world_b.ring.drain(&world_b.root, None, false);
    }
    assert!(world_b.ring.has_debt(), "debt pending");
    if let Some(feed) = world_b.registry.live_feed(&world_b.root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }
    let old_id_b = crate::feed::dir_identity(&world_b.root.0).unwrap();
    let moved_b = world_b.root.0.with_file_name("ws-debt-retire-old");
    std::fs::rename(&world_b.root.0, &moved_b).unwrap();
    std::fs::create_dir_all(&world_b.root.0).unwrap();
    assert_ne!(
        crate::feed::dir_identity(&world_b.root.0).unwrap(),
        old_id_b
    );
    let target_b = world_b.root.0.join(THEIRS);
    std::fs::create_dir_all(target_b.parent().unwrap()).unwrap();
    std::fs::write(&target_b, &numbered_b).unwrap();

    let err_b = world_b
        .ring
        .prepare_unvouchable_unquiesced(&world_b.root, &world_b.registry)
        .expect_err("prepare_unvouchable_unquiesced must refuse replaced root before drain");
    assert_eq!(err_b.code, ErrorCode::WorkspaceBusy, "{err_b:?}");
    assert!(
        world_b.registry.published_memo(&world_b.root.0).is_none(),
        "prepare_unvouchable_unquiesced must retire stale replaced-root memo so retries do not wedge"
    );
}

/// PR #657 R2 P1 #5b (3/4): `settle_step` must not publish an off-lock staged
/// frame when `watch.debt` / `watch.body_ver` changed during `stage`, or it
/// drops/double-fires hooks relative to the updated baseline.
#[test]
fn r2_p1_5b_settle_step_does_not_publish_stale_staged_frame_after_debt_settles() {
    let mut world = World::new(false);
    arm_hook(&world);
    // Start THEIRS at `status: review` (`v0`).
    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves THEIRS `review (v0) -> todo (v1)` (0 intents).
    let v1 = card("todo");
    std::fs::write(&theirs, &v1).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    // Clear THEIRS and drain past LATE_WAITS so `watch.debt[THEIRS] = v0 (review)`.
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "v0 (review) held in watch.debt");

    // Restore `v1 (todo)` and park `drain` at `pause_before_debt_absorb`
    // (evaluated `v0 review -> v1 todo` = 0 intents, so no flock needed).
    std::fs::write(&theirs, &v1).unwrap();
    let (d_announce, d_announced) = std::sync::mpsc::channel();
    let (d_resume, d_resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((d_announce, d_resumed));

    let ring = Arc::clone(&world.ring);
    let ws_root = world.root.clone();
    let cache = world.registry.domain_cache(&world.root.0);
    std::thread::scope(|scope| {
        let drainer = scope.spawn(move || ring.drain(&ws_root, None, false));
        d_announced.recv_timeout(Duration::from_secs(10)).unwrap();

        // Outside edit moves THEIRS `todo (v1) -> review (v2)` (MUST fire 1 intent!).
        let v2 = format!("{}\nBack to review.\n", card("review"));
        std::fs::write(&theirs, &v2).unwrap();
        read(&world);

        // Start `settle` (holding `write.lock`) parked right after `stage`:
        // `stage` saw `step.held = v0 (review) -> v2 (review)` => 0 intents!
        let (s_announce, s_announced) = std::sync::mpsc::channel();
        let (s_resume, s_resumed) = std::sync::mpsc::channel();
        *world.ring.pause_after_settle_stage.lock().unwrap() = Some((s_announce, s_resumed));

        let reg_s = &world.registry;
        let ring_s = Arc::clone(&world.ring);
        let ws_s = world.root.clone();
        let cache_s = Arc::clone(&cache);
        let settler = scope.spawn(move || {
            let _flock = fs::WriteLock::acquire(&ws_s).unwrap();
            ring_s
                .settle(reg_s, &ws_s, &cache_s, None, None, &Bodies::new())
                .unwrap()
        });
        s_announced.recv_timeout(Duration::from_secs(10)).unwrap();

        // Resume `drain` while `settle` holds `write.lock`: `drain` has 0
        // effects (`needs_frame == false`), clears `watch.debt[THEIRS]`, and
        // absorbs `v1 (todo)` into `watcher` (bumping `debt_epoch` & `body_ver`).
        d_resume.send(()).unwrap();
        drainer.join().unwrap();

        s_resume.send(()).unwrap();
        let _ = settler.join().unwrap();
    });

    // Drain any reserved hole so all frames land.
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = receive(&world, "R2 P1 #5b settle_step stale stage", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "settle_step must reject stale staged frame (v0->v2 = 0 intents) and fire v1(todo)->v2(review)"
    );
}

#[derive(Debug, Default)]
struct FailPinBacking {
    fail_pin: Arc<AtomicBool>,
    lasting_pin: Arc<AtomicBool>,
    fail_retain: Arc<AtomicBool>,
    lasting_retain: Arc<AtomicBool>,
    fail_retain_matching: Arc<Mutex<Option<Vec<u8>>>>,
}

#[derive(Debug)]
struct FailPinVersion {
    raw: model::bytes::SharedBytes,
    fail_pin: Arc<AtomicBool>,
    lasting_pin: Arc<AtomicBool>,
}

impl model::bytes::RetainedBytes for FailPinVersion {
    fn identity(&self) -> model::bytes::ByteIdentity {
        model::bytes::ByteIdentity {
            digest: model::leaf_digest(self.raw.as_bytes()),
            len: self.raw.len() as u64,
        }
    }

    fn pin(&self) -> std::io::Result<Box<dyn model::bytes::ByteLease>> {
        if self.lasting_pin.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "injected lasting pin_bytes error",
            ));
        }
        if self.fail_pin.load(Ordering::SeqCst) {
            return Err(model::catalog::transient(
                "injected transient pin_bytes error",
            ));
        }
        Ok(Box::new(self.raw.clone()))
    }
}

impl model::bytes::ByteRetention for FailPinBacking {
    fn retain(&self, bytes: Vec<u8>) -> std::io::Result<Arc<dyn model::bytes::RetainedBytes>> {
        if self.lasting_retain.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "injected lasting ENOSPC retain error",
            ));
        }
        if self.fail_retain.load(Ordering::SeqCst) {
            return Err(model::catalog::transient("injected transient retain error"));
        }
        if self
            .fail_retain_matching
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|needle| needle == bytes.as_slice())
        {
            return Err(model::catalog::transient(
                "injected path-targeted transient retain error",
            ));
        }
        Ok(Arc::new(FailPinVersion {
            raw: model::bytes::SharedBytes::from(bytes),
            fail_pin: Arc::clone(&self.fail_pin),
            lasting_pin: Arc::clone(&self.lasting_pin),
        }))
    }
}

/// PR #657 R3 P1 #1 (3/4): pre-handover flushes (`prepare_unvouchable_unquiesced`,
/// `flush_detect_prewalked`, `flush_detect`) must refuse `WorkspaceBusy` on
/// their final convergence returns whenever `watch.has_debt()` or `!holes.is_empty()`
/// remains true after `drain(..., true)`.
#[test]
fn r3_p1_1_pre_handover_flushes_refuse_busy_when_debt_remains_unsettled() {
    for mode in [
        "flush_detect",
        "flush_detect_prewalked",
        "prepare_unvouchable",
    ] {
        let mut world = World::new(false);
        let backing = Arc::new(FailPinBacking::default());
        let _ = world.sub.take();
        world.ring = Arc::new(WorkspaceRing::with_retention(
            &world.root,
            backing.clone() as Arc<dyn model::bytes::ByteRetention>,
        ));
        world.sub = Some(world.ring.subscribe());
        arm_hook(&world);
        let _ = world.ring.prime(&world.root, &world.registry).unwrap();
        let theirs = world.root.0.join(THEIRS);
        std::fs::write(&theirs, card("review")).unwrap();
        let numbered = std::fs::read_to_string(&theirs).unwrap();
        land_burst(&mut world);
        world.put_at("notes/b.md", 0).unwrap();
        std::fs::write(&theirs, "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "{mode}: debt pending");

        // Restore returning bytes so `watch.root == memo.overlay_root`
        // (`stands_at` is true), but inject transient `pin_bytes` Err so
        // `drain(..., true)` cannot settle `watch.debt`.
        std::fs::write(&theirs, &numbered).unwrap();
        read(&world);
        backing.fail_pin.store(true, Ordering::SeqCst);

        let err = match mode {
            "flush_detect" => world
                .ring
                .flush_detect(&world.root, &world.registry, Duration::from_secs(10))
                .expect_err("flush_detect must refuse WorkspaceBusy when debt remains unsettled"),
            "flush_detect_prewalked" => world
                .ring
                .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
                .expect_err(
                    "flush_detect_prewalked must refuse WorkspaceBusy when debt remains unsettled",
                ),
            "prepare_unvouchable" => world
                .ring
                .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                .expect_err(
                    "prepare_unvouchable must refuse WorkspaceBusy when debt remains unsettled",
                ),
            _ => unreachable!(),
        };
        assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "{mode}: expected WorkspaceBusy, got {err:?}"
        );
        assert!(world.ring.has_debt(), "{mode}: debt preserved for retry");
    }
}

/// PR #657 R3 P1 #2 (2/4): when `drain_counted`'s `unfed_flock` retry cap is
/// reached while a 3rd concurrent door just handed/committed bytes for a still-
/// unfed path, `drain_counted` must leave the hole open (`break None`) instead
/// of falling through to `watch::fill` with stale `minted` and dropping that
/// path's armed hook.
#[test]
fn r3_p1_2_drain_unfed_retry_cap_leaves_hole_open_instead_of_dropping_hook() {
    let mut world = World::new(false);
    arm_hook(&world);
    let paths = ["tasks/a.md", "tasks/b.md", "tasks/c.md"];
    std::fs::create_dir_all(world.root.0.join("tasks")).unwrap();
    for p in paths {
        std::fs::write(world.root.0.join(p), card("todo")).unwrap();
    }
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves all 3 cards `todo -> review`, numbered as Hole 1.
    let mut numbered = BTreeMap::new();
    for (i, p) in paths.iter().enumerate() {
        let body = format!("{}\nCard {i}.\n", card("review"));
        std::fs::write(world.root.0.join(p), &body).unwrap();
        numbered.insert(*p, body);
    }
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    assert!(world.ring.has_untold(), "Hole 1 open");

    // Clear all 3 on disk and drain LATE_WAITS times so the next drain runs
    // `Late::mint` with `unfed = {a, b, c}`.
    for p in paths {
        std::fs::write(world.root.0.join(p), "").unwrap();
    }
    for _ in 0..LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }

    let (a0, r0) = std::sync::mpsc::channel();
    let (s0, k0) = std::sync::mpsc::channel();
    *world.ring.pause_before_hole_fill.lock().unwrap() = Some((a0, k0));

    let ring = Arc::clone(&world.ring);
    let ws_root = world.root.clone();
    std::thread::scope(|scope| {
        let drainer = scope.spawn(move || ring.drain(&ws_root, None, false));

        // Initial mint parked: Door 1 commits `cards/a.md` (triggers retry 1).
        r0.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::write(world.root.0.join(paths[0]), &numbered[paths[0]]).unwrap();
        set_key(&world, paths[0], "owner", "alice");

        let (a1, r1) = std::sync::mpsc::channel();
        let (s1, k1) = std::sync::mpsc::channel();
        *world.ring.pause_before_hole_fill_retry.lock().unwrap() = Some((a1, k1));
        s0.send(()).unwrap();

        // Retry 1 parked: Door 2 commits `cards/b.md` (triggers retry 2).
        r1.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::write(world.root.0.join(paths[1]), &numbered[paths[1]]).unwrap();
        set_key(&world, paths[1], "owner", "alice");

        let (a2, r2) = std::sync::mpsc::channel();
        let (s2, k2) = std::sync::mpsc::channel();
        *world.ring.pause_before_hole_fill_retry.lock().unwrap() = Some((a2, k2));
        s1.send(()).unwrap();

        // Retry 2 parked (unfed_retries == 2): Door 3 commits `cards/c.md`.
        r2.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::write(world.root.0.join(paths[2]), &numbered[paths[2]]).unwrap();
        set_key(&world, paths[2], "owner", "alice");
        s2.send(()).unwrap();

        drainer.join().unwrap();
    });

    // Next drain finishes the open hole cleanly if retry cap left it open.
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert!(!world.ring.has_untold(), "hole drained");
    assert!(!world.ring.has_debt(), "no stale debt left behind");
    let frames = receive(&world, "R3 P1 #2 retry cap", &root, seq);
    assert_eq!(
        intents(&frames),
        3,
        "all 3 concurrent door commits (a, b, c) must fire their armed hooks"
    );
}

/// PR #657 R3 P1 #3a (1/4): when a domain-config commit drops an indebted
/// member (`drafts/x.md`) via rescope (`overlay_membership`), `evaluate_record_debt`
/// must evaluate its earlier attested edit against its verified disk bytes
/// instead of pushing it to `clear_without_effects` and dropping the armed hook.
#[test]
fn r3_p1_3a_domain_config_rescope_evaluates_debt_on_departing_member() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/x.md";
    std::fs::write(world.root.0.join(target), card("todo")).unwrap();
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves `tasks/x.md` `todo -> review`, numbered as Hole 1.
    let review_body = card("review");
    std::fs::write(world.root.0.join(target), &review_body).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    // Clear `tasks/x.md` and drain past LATE_WAITS -> `tasks/x.md` in `watch.debt`.
    std::fs::write(world.root.0.join(target), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/x.md in watch.debt");

    // Restore `tasks/x.md` on disk (matching watch.behind), then commit
    // `meridian/domain.md` ignoring `tasks/x.md` BEFORE any drain runs.
    std::fs::write(world.root.0.join(target), &review_body).unwrap();
    let ignore_target = "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n";
    world
        .create(fs::domain::DOMAIN_CONFIG_PATH, ignore_target.to_owned())
        .unwrap();

    assert!(
        !world.ring.has_debt(),
        "departing member debt settled and cleared on rescope commit"
    );
    let frames = receive(&world, "R3 P1 #3a rescope departing debt", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "rescope commit must fire the armed hook for tasks/x.md's earlier attested edit"
    );
}

/// PR #657 R3 P1 #3b + PR #692 R1 #2: when `before_handle.pin_bytes` fails
/// during `record()` as `THEIRS` leaves `watch.behind`'s `v1` state, `record()`
/// must drop debt honestly in one place (enforced by `WatchState::move_onto`)
/// so debt never strands handover or mis-evaluates `(v0, v2)` on recovery;
/// meanwhile `drain()` preserves debt on retryable `pin_bytes` faults while
/// `THEIRS` still stands at `v1` in `watch.behind`.
#[test]
fn r3_p1_3b_record_debt_drops_honestly_on_pin_bytes_error_as_path_leaves_behind() {
    use wire_serve::seq::SeqSink as _;

    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    let pre_door = format!("{}\nOvertaken.\n", card("review"));
    let door_body = format!("{}\nDoor edit.\n", card("review"));
    let cache = world.registry.domain_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    plane.pre_commit(&[(THEIRS, pre_door.as_bytes())]);

    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(&theirs, &door_body).unwrap();
    let after_root = disk(&world);
    let commit_seq = plane.allocate(&before_root, &after_root, &[]);
    let frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(THEIRS.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, THEIRS))),
            nodes: Vec::new(),
        }],
    );

    // Inject `pin_bytes` error during `record()` as `THEIRS` leaves `v1`.
    backing.fail_pin.store(true, Ordering::SeqCst);
    {
        let mut memo = cache.lock().unwrap();
        let _ = memo.root(&world.root).unwrap();
        let publish = plane.prepare_commit_written(&mut memo, &[(THEIRS, &door_body)]);
        drop(memo);
        publish(&frame);
    }

    assert!(
        !world.ring.has_debt(),
        "pin_bytes Err in evaluate_record_debt must drop debt honestly as path leaves watch.behind"
    );
    backing.fail_pin.store(false, Ordering::SeqCst);
    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("handover prepare must succeed without stranded debt");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("handover flush must succeed without stranded debt");
}

/// PR #692 R1 row 692-1 (3/3): when a departing rescope member's disk bytes
/// disagree with `watch.behind[P]` (unrecoverable `after`), `record()` must
/// not strand `watch.debt[P]` after `move_onto` removes `P` from `watch.behind`,
/// or every subsequent pre-handover flush returns `WorkspaceBusy` forever.
#[test]
fn pr692_r1_1_departing_rescope_with_unrecoverable_after_does_not_wedge_handover() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/x.md";
    std::fs::write(world.root.0.join(target), card("todo")).unwrap();
    world.fresh_ring();
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves `tasks/x.md` `todo -> review`, numbered as Hole 1.
    std::fs::write(world.root.0.join(target), card("review")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    // Overwrite `tasks/x.md` on disk with non-matching bytes and drain past
    // `LATE_WAITS` so `tasks/x.md` lands in `watch.debt` with `watch.behind`
    // holding `leaf(review)`, while disk holds `""`.
    std::fs::write(world.root.0.join(target), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/x.md in watch.debt");

    // Commit `meridian/domain.md` ignoring `tasks/x.md` while disk still
    // disagrees with `watch.behind["tasks/x.md"]` (`after` is unrecoverable).
    let ignore_target = "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n";
    world
        .create(fs::domain::DOMAIN_CONFIG_PATH, ignore_target.to_owned())
        .unwrap();

    // Now run the real pre-handover flush sequence (`prepare_unvouchable_unquiesced`
    // + `flush_detect_prewalked`): must succeed rather than wedging forever with
    // `WorkspaceBusy` on stranded debt.
    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("pre-handover prepare_unvouchable_unquiesced must not wedge on stranded debt");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("pre-handover flush_detect_prewalked must not wedge on stranded debt");
    assert!(
        !world.ring.has_debt(),
        "unrecoverable departing debt must be cleared, not stranded"
    );
}

/// PR #692 R1 row 692-2a (3/3): when a door overwrites an indebted path
/// (`v0 = todo`, outside burst `v1 = todo` + body, door commits `v2 = review`)
/// while `before_handle.pin_bytes` fails during `record()`, `record()` drops
/// the debt honestly as the path leaves `watch.behind`'s `v1` state instead of
/// keeping `watch.debt[P]` alive to later evaluate `(v0 = todo, v2 = review)`
/// on the door's own edit (or stranding debt if `v2 == v0`).
#[test]
fn pr692_r1_2a_pin_bytes_error_during_record_never_fires_on_door_edit_or_strands() {
    use wire_serve::seq::SeqSink as _;

    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves `THEIRS` from `v0 = todo` to `v1 = todo` + extra line
    // (no status transition -> no hook should fire).
    let theirs = world.root.0.join(THEIRS);
    let v1_todo = format!("{}\nOutside edit.\n", card("todo"));
    std::fs::write(&theirs, &v1_todo).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    // Door captures `pre_commit = v1 (todo)` and commits `v2 = review`
    // (the door's own status transition!) while `pin_bytes` fails.
    let v2_door_review = card("review");
    let cache = world.registry.domain_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    plane.pre_commit(&[(THEIRS, v1_todo.as_bytes())]);

    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(&theirs, &v2_door_review).unwrap();
    let after_root = disk(&world);
    let commit_seq = plane.allocate(&before_root, &after_root, &[]);
    let frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(THEIRS.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, THEIRS))),
            nodes: Vec::new(),
        }],
    );

    backing.fail_pin.store(true, Ordering::SeqCst);
    {
        let mut memo = cache.lock().unwrap();
        let _ = memo.root(&world.root).unwrap();
        let publish = plane.prepare_commit_written(&mut memo, &[(THEIRS, &v2_door_review)]);
        drop(memo);
        publish(&frame);
    }
    assert!(
        !world.ring.has_debt(),
        "debt must be dropped honestly when path leaves v1 in watch.behind"
    );

    // Clear the error and drain: must NOT fire an external hook on the door's
    // own `v2 = review` edit, and handover must succeed.
    backing.fail_pin.store(false, Ordering::SeqCst);
    world.ring.drain(&world.root, None, false);
    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("handover prepare must succeed");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("handover flush must succeed");
    let frames = receive(
        &world,
        "692-2a record pin_bytes err no door hook",
        &root,
        seq,
    );
    assert_eq!(
        intents(&frames),
        0,
        "external armed hook must NOT fire on the door's own v2 = review edit"
    );
}

/// PR #692 R1 row 692-2b (3/3): when `record()` falls back to `follow_blind`
/// (`behind[P] = [0; 32]`) during a `pin_bytes` error, dropping debt honestly
/// as `P` leaves `v1` in `watch.behind` ensures handover never wedges on
/// `[0; 32]`.
#[test]
fn pr692_r1_2b_pin_bytes_error_across_follow_blind_does_not_wedge_handover() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    let v1_review = card("review");
    std::fs::write(&theirs, &v1_review).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    let v2_body = card("todo");
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(&theirs, &v2_body).unwrap();
    let after_root = disk(&world);
    let commit_seq =
        wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
    let mut frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(THEIRS.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, THEIRS))),
            nodes: Vec::new(),
        }],
    );

    let mut pre_commit = BTreeMap::new();
    pre_commit.insert(THEIRS.to_owned(), v1_review.into_bytes());
    backing.fail_pin.store(true, Ordering::SeqCst);
    let root_id = world.ring.test_root_id();
    world.ring.record(
        &world.root,
        Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
        Vec::new(),
        &pre_commit,
        root_id,
        &mut frame,
    );
    assert!(
        !world.ring.has_debt(),
        "debt must not remain stranded across follow_blind ([0; 32])"
    );

    backing.fail_pin.store(false, Ordering::SeqCst);
    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("handover prepare must not wedge after follow_blind");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("handover flush must not wedge after follow_blind");
}

/// PR #692 R1 row 692-2c (3/3): while a path still stands at `v1` in
/// `watch.behind`, `drain()` distinguishes retryable `pin_bytes` errors
/// (preserving debt until recovery, then firing `(v0, v1)`) from lasting
/// `pin_bytes` errors (clearing debt honestly so handover never wedges).
#[test]
fn pr692_r1_2c_drain_distinguishes_retryable_and_lasting_pin_bytes_errors() {
    for mode in [
        "record_lasting",
        "drain_lasting",
        "drain_retryable_recovers",
    ] {
        let mut world = World::new(false);
        let backing = Arc::new(FailPinBacking::default());
        let _ = world.sub.take();
        world.ring = Arc::new(WorkspaceRing::with_retention(
            &world.root,
            backing.clone() as Arc<dyn model::bytes::ByteRetention>,
        ));
        world.sub = Some(world.ring.subscribe());
        arm_hook(&world);
        let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

        let theirs = world.root.0.join(THEIRS);
        let v1_review = card("review");
        std::fs::write(&theirs, &v1_review).unwrap();
        land_burst(&mut world);
        world.put_at("notes/b.md", 0).unwrap();
        std::fs::write(&theirs, "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "{mode}: THEIRS in watch.debt");

        match mode {
            "record_lasting" => {
                std::fs::write(&theirs, &v1_review).unwrap();
                backing.lasting_pin.store(true, Ordering::SeqCst);
                set_key(&world, THEIRS, "owner", "alice");
                assert!(
                    !world.ring.has_debt(),
                    "{mode}: lasting pin_bytes error must clear debt"
                );
            }
            "drain_lasting" => {
                std::fs::write(&theirs, &v1_review).unwrap();
                read(&world);
                backing.lasting_pin.store(true, Ordering::SeqCst);
                world.ring.drain(&world.root, None, false);
                assert!(
                    !world.ring.has_debt(),
                    "{mode}: lasting pin_bytes error in drain must clear debt"
                );
            }
            "drain_retryable_recovers" => {
                std::fs::write(&theirs, &v1_review).unwrap();
                read(&world);
                backing.fail_pin.store(true, Ordering::SeqCst);
                world.ring.drain(&world.root, None, false);
                assert!(
                    world.ring.has_debt(),
                    "{mode}: retryable pin_bytes error must preserve debt while path stands in behind"
                );
                backing.fail_pin.store(false, Ordering::SeqCst);
                world.ring.drain(&world.root, None, false);
                assert!(
                    !world.ring.has_debt(),
                    "{mode}: debt must settle and clear once retryable error recovers"
                );
                let frames = receive(&world, mode, &root, seq);
                assert_eq!(
                    intents(&frames),
                    1,
                    "{mode}: recovered retryable drain debt must fire v0->v1 hook"
                );
            }
            _ => unreachable!(),
        }

        let prep = world
            .ring
            .prepare_unvouchable_unquiesced(&world.root, &world.registry)
            .expect("handover prepare must succeed");
        assert_eq!(prep, UnquiescedPrep::Prepared);
        world
            .ring
            .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
            .expect("handover flush_detect_prewalked must succeed");
    }
}

/// PR #692 R1 row 692-3 (3/3): reading a departing rescope member's disk bytes
/// in `evaluate_record_debt` must use a non-blocking, no-follow regular-file
/// read so a FIFO at the path never hangs `.meridian/write.lock`.
#[cfg(unix)]
#[test]
fn pr692_r1_3_departing_rescope_fifo_does_not_hang_record() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/x.md";
    let target_path = world.root.0.join(target);
    std::fs::write(&target_path, card("todo")).unwrap();
    world.fresh_ring();
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    std::fs::write(&target_path, card("review")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&target_path, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/x.md in watch.debt");

    // Replace `tasks/x.md` with a FIFO (no writer). A plain `std::fs::read`
    // blocks indefinitely on `open(O_RDONLY)`.
    std::fs::remove_file(&target_path).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(&target_path)
        .status()
        .expect("mkfifo available");
    assert!(status.success(), "mkfifo failed");

    let ignore_target = "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n".to_owned();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let fifo_unblock = target_path.clone();
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let res = world.create(fs::domain::DOMAIN_CONFIG_PATH, ignore_target);
            let _ = done_tx.send(res);
        });
        if let Ok(res) = done_rx.recv_timeout(Duration::from_secs(2)) {
            res.expect("rescope commit over departing FIFO must succeed without hanging");
        } else {
            // Unblock a hung `std::fs::read` on the FIFO and close the
            // write end immediately so `read_to_end` sees EOF, then fail RED.
            drop(std::fs::OpenOptions::new().write(true).open(&fifo_unblock));
            let _ = handle.join();
            panic!("record() hung on departing rescope FIFO (plain std::fs::read)");
        }
        handle.join().unwrap();
    });
    assert!(
        !world.ring.has_debt(),
        "departing FIFO debt must be cleared, not stranded"
    );
}

/// PR #692 R1 row 692-4 (2/3): when a domain-config rescope takes the
/// `Follow::Whole` path (`journal_moved == None`), `record()` must still
/// discover departing indebted members from `seen.leaves`, evaluate them
/// against verified disk bytes, attach hook effects, and clear their debt.
#[test]
fn pr692_r1_4_follow_whole_rescope_settles_departing_debt_without_stranding() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/x.md";
    std::fs::write(world.root.0.join(target), card("todo")).unwrap();
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    let review_body = card("review");
    std::fs::write(world.root.0.join(target), &review_body).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    std::fs::write(world.root.0.join(target), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/x.md in watch.debt");

    // Force `Follow::Whole` on `capture_follow` and restore verified disk bytes.
    std::fs::write(world.root.0.join(target), &review_body).unwrap();
    world.ring.follow_whole.store(true, Ordering::SeqCst);
    let ignore_target = "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n";
    world
        .create(fs::domain::DOMAIN_CONFIG_PATH, ignore_target.to_owned())
        .unwrap();

    assert!(
        !world.ring.has_debt(),
        "Follow::Whole rescope must settle and clear departing member debt"
    );
    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("handover prepare must not wedge after Follow::Whole rescope");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("handover flush must not wedge after Follow::Whole rescope");

    let frames = receive(&world, "692-4 Follow::Whole departing rescope", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "Follow::Whole rescope must fire the armed hook for departing tasks/x.md"
    );
}

/// PR #692 R1 + PR #672: `flush_drain_only` must refuse `WorkspaceBusy` if
/// untold holes or unsettled hook debt remain after `drain_within`.
#[test]
fn pr692_r1_flush_drain_only_refuses_busy_when_debt_remains_unsettled() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "debt pending");

    std::fs::write(&theirs, &numbered).unwrap();
    read(&world);
    backing.fail_pin.store(true, Ordering::SeqCst);

    let err = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10))
        .expect_err("flush_drain_only must refuse WorkspaceBusy when debt remains unsettled");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert!(world.ring.has_debt(), "retryable debt preserved");
}

// ---------------------------------------------------------------------------
// PR #696 R3 P1 #2 red-first gates (`prepare_unvouchable_unquiesced` retry
// wedge + `CheckedRoot` bound to `WorkspaceRing` root identity)
// ---------------------------------------------------------------------------

/// Replace `world.root` (`R1 -> R2`) while placing armed hook files and
/// returning `THEIRS` bytes on `R2` so any illicit cross-root drain off `R2`
/// would match `R1`'s `behind`/`debt` and fire `task.review-notify`.
#[cfg(unix)]
fn replace_root_with_r2_returning_theirs(world: &World, suffix: &str, numbered: &str) {
    if let Some(feed) = world.registry.live_feed(&world.root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }
    let armed_rules =
        std::fs::read_to_string(world.root.0.join(policy::armed::ARMED_RULES_PATH)).unwrap();
    let old_id = crate::feed::dir_identity(&world.root.0).unwrap();
    let moved = world.root.0.with_file_name(format!("ws-r3-{suffix}-old"));
    std::fs::rename(&world.root.0, &moved).unwrap();
    std::fs::create_dir_all(&world.root.0).unwrap();
    assert_ne!(crate::feed::dir_identity(&world.root.0).unwrap(), old_id);
    for (rel, text) in [
        ("review-notify.md", HOOK_PAGE),
        (THEIRS, numbered),
        (policy::armed::ARMED_RULES_PATH, armed_rules.as_str()),
        (fs::domain::ATTESTED_MARKER_PATH, ""),
    ] {
        let path = world.root.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// R3 P1 #2a: after `prepare_unvouchable_unquiesced` refuses a replaced root
/// with pending `R1` debt or open `R1` holes (retiring the stale memo), a
/// direct handover retry MUST NOT wedge on `existing_domain_cache == None` and
/// MUST NOT drain `R1`'s debt/holes off `R2`'s disk (zero `R1` hook intents).
#[cfg(unix)]
#[test]
fn handover_replaced_root_r3_p1_2a_direct_retry_after_retire_does_not_wedge_on_debt_or_holes() {
    // Part 1: pending R1 hook debt.
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "precondition: R1 debt pending");
    let seq_before = world.ring.seq();

    replace_root_with_r2_returning_theirs(&world, "retry-debt", &numbered);

    let err1 = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect_err("first prepare_unvouchable_unquiesced must refuse replaced root");
    assert_eq!(err1.code, ErrorCode::WorkspaceBusy, "{err1:?}");
    let frames_after_1 = world.ring.frames_after(seq_before);
    assert!(
        frames_after_1.is_empty(),
        "first prep must emit zero cross-root frames (got {frames_after_1:?})"
    );
    assert_eq!(
        intents(&frames_after_1),
        0,
        "first prep must fire zero hooks on R2 bytes"
    );

    // Direct handover retry (no external warm in between) must recover onto R2
    // without wedging on `existing_domain_cache == None`.
    let prep2 = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("direct retry of prepare_unvouchable_unquiesced must not wedge on R2");
    assert_eq!(prep2, UnquiescedPrep::Prepared);
    assert!(!world.ring.has_debt(), "dead R1 debt must be cleared");
    assert!(!world.ring.has_untold(), "no open holes after R2 prep");
    assert_eq!(
        world.ring.watch_root(),
        Some(disk(&world)),
        "ring watch baseline must stand on R2 disk root after retry"
    );
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(2))
        .expect("quiesced flush_detect_prewalked must succeed after R2 prep");

    // Part 2: open R1 hole (`state.holes` non-empty).
    let mut world_h = World::new(false);
    let _ = numbered_review(&mut world_h);
    let theirs_h = world_h.root.0.join(THEIRS);
    let numbered_h = std::fs::read_to_string(&theirs_h).unwrap();
    assert!(world_h.ring.has_untold(), "precondition: R1 hole open");
    let seq_h_before = world_h.ring.seq();

    replace_root_with_r2_returning_theirs(&world_h, "retry-hole", &numbered_h);

    let err_h1 = world_h
        .ring
        .prepare_unvouchable_unquiesced(&world_h.root, &world_h.registry)
        .expect_err(
            "first prepare_unvouchable_unquiesced must refuse replaced root with open hole",
        );
    assert_eq!(err_h1.code, ErrorCode::WorkspaceBusy, "{err_h1:?}");
    assert!(
        world_h.ring.frames_after(seq_h_before).is_empty(),
        "first prep with open hole must emit zero cross-root frames"
    );

    let prep_h2 = world_h
        .ring
        .prepare_unvouchable_unquiesced(&world_h.root, &world_h.registry)
        .expect("direct retry of prepare_unvouchable_unquiesced with open hole must not wedge");
    assert_eq!(prep_h2, UnquiescedPrep::Prepared);
    assert!(!world_h.ring.has_untold(), "dead R1 hole must be cleared");
    assert!(!world_h.ring.has_debt(), "no R1 debt after R2 prep");
    assert_eq!(
        world_h.ring.watch_root(),
        Some(disk(&world_h)),
        "ring watch baseline must stand on R2 disk root after hole retry"
    );
}

/// R3 P1 #2b: after `R1 -> R2` replacement and a concurrent `R2` warm (so
/// `domain_caches` holds a valid `Cache(R2)` with `memo_root_ids == Some(I2)`),
/// `CheckedRoot(R2)` must NEVER pair with the `R1` `WorkspaceRing` and drain
/// `R1`'s hook debt off `R2`'s disk on any handover path.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r3_p1_2b_concurrent_r2_warm_never_drains_r1_debt_off_r2_disk() {
    for mode in [
        "flush_detect",
        "flush_detect_prewalked",
        "flush_drain_only",
        "prepare_unvouchable",
    ] {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        let theirs = world.root.0.join(THEIRS);
        let numbered = std::fs::read_to_string(&theirs).unwrap();
        std::fs::write(&theirs, "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(
            world.ring.has_debt(),
            "{mode}: precondition R1 debt pending"
        );
        let seq_before = world.ring.seq();

        replace_root_with_r2_returning_theirs(&world, &format!("warm-{mode}"), &numbered);

        // Retire R1's stale memo, then simulate a concurrent reader warming R2
        // so `domain_caches` now publishes a valid `Cache(R2)` matching disk.
        assert!(
            world
                .registry
                .retire_if_published_root_invalid(&world.root.0),
            "{mode}: stale R1 memo must retire"
        );
        let cache_r2 = world.registry.domain_cache(&world.root.0);
        let _ = observe(&world.registry, &world.root, &cache_r2);
        assert!(
            world
                .registry
                .require_published_cache_root(&world.root.0, &cache_r2)
                .is_ok(),
            "{mode}: precondition Cache(R2) is published and valid for R2"
        );

        let err = match mode {
            "flush_detect" => world
                .ring
                .flush_detect(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err("flush_detect must refuse R1 ring paired with Cache(R2)"),
            "flush_detect_prewalked" => world
                .ring
                .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err("flush_detect_prewalked must refuse R1 ring paired with Cache(R2)"),
            "flush_drain_only" => world
                .ring
                .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
                .expect_err("flush_drain_only must refuse R1 ring paired with Cache(R2)"),
            "prepare_unvouchable" => world
                .ring
                .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                .expect_err("prepare_unvouchable must refuse draining R1 debt with Cache(R2)"),
            _ => unreachable!(),
        };
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{mode}: {err:?}");
        let frames = world.ring.frames_after(seq_before);
        assert!(
            frames.is_empty(),
            "{mode}: must emit ZERO cross-root debt frames onto R1 ring (got {frames:?})"
        );
        assert_eq!(
            intents(&frames),
            0,
            "{mode}: must fire ZERO R1 hook intents off R2 disk"
        );
        if mode == "prepare_unvouchable" {
            assert!(
                !world.ring.has_debt(),
                "prepare_unvouchable must abandon dead R1 debt without draining R2"
            );
            let prep2 = world
                .ring
                .prepare_unvouchable_unquiesced(&world.root, &world.registry)
                .expect("retry after abandoning R1 debt must succeed with existing Cache(R2)");
            assert_eq!(prep2, UnquiescedPrep::Prepared);
        } else if mode == "flush_drain_only" {
            assert!(
                !world.ring.has_debt(),
                "flush_drain_only must abandon dead R1 debt under R2 flock without draining R2"
            );
            let retry = world
                .ring
                .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
                .expect("retry of flush_drain_only after abandoning R1 debt must succeed");
            assert!(!retry, "abandoned dead R1 debt must emit nothing on retry");
        } else {
            assert!(
                world.ring.has_debt(),
                "{mode}: quiesced path must not clear R1 debt against Cache(R2)"
            );
        }
    }
}

/// PR #713 R1 P0 #1a (data-integrity, adversarial): `abandon_replaced_root_pending`
/// called from unquiesced `prepare_unvouchable_unquiesced` MUST NOT call
/// `RootRing::skip_unread()` without holding `.meridian/write.lock`.
#[cfg(unix)]
#[test]
fn pr713_r1_p0_abandon_without_write_lock_races_live_r2_door_allocate_advance() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    assert!(world.ring.has_untold(), "precondition: R1 open hole exists");

    replace_root_with_r2_returning_theirs(&world, "p0-flock-race", &numbered);
    assert!(
        world
            .registry
            .retire_if_published_root_invalid(&world.root.0),
        "stale R1 memo retired"
    );
    let cache_r2 = world.registry.domain_cache(&world.root.0);
    let root_r2 = observe(&world.registry, &world.root, &cache_r2);

    // Hold `.meridian/write.lock` as a live R2 write door does across
    // `allocate -> disk commit -> advance`.
    let write_lock = fs::WriteLock::acquire(&world.root).expect("acquire R2 write.lock");
    let root_after = Root(format!("{}-after", root_r2.0));
    let door_seq = wire_serve::seq::SeqSink::allocate(&*world.ring, &root_r2, &root_after, &[]);

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let ring_ref = &world.ring;
        let reg_ref = &world.registry;
        let root_ref = &world.root;
        let prep_handle = s.spawn(move || {
            let res = ring_ref.prepare_unvouchable_unquiesced(root_ref, reg_ref);
            let _ = done_tx.send(());
            res
        });

        let finished_under_lock = done_rx.recv_timeout(Duration::from_millis(200)).is_ok();
        let seq_before_commit = world.ring.seq();

        let frame = wire_serve::write::assemble_delta(
            door_seq,
            root_r2.clone(),
            root_after.clone(),
            Some("door".to_owned()),
            None,
            Vec::new(),
        );
        wire_serve::seq::SeqSink::committed(&*world.ring, &frame);
        let lost_after_door_prev = world.ring.state().ring.lost_after(door_seq - 1);
        let lost_after_door = world.ring.state().ring.lost_after(door_seq);
        let tip_after_commit = world.ring.seq();
        let frames_visible = world.ring.frames_for(door_seq - 1);
        drop(write_lock);

        let _ = prep_handle.join().unwrap();

        assert!(
            !lost_after_door && !lost_after_door_prev,
            "committed R2 door seq {door_seq} must not be behind evicted watermark \
             (finished_under_lock={finished_under_lock}, seq_before_commit={seq_before_commit}, \
              tip={tip_after_commit}, lost_after(N-1)={lost_after_door_prev}, \
              lost_after(N)={lost_after_door}, frames_for={frames_visible:?})"
        );
        assert!(
            !finished_under_lock && seq_before_commit < door_seq && tip_after_commit == door_seq,
            "prepare_unvouchable_unquiesced must wait on .meridian/write.lock instead of calling \
             skip_unread() off-lock (finished_under_lock={finished_under_lock}, \
             door_seq={door_seq}, seq_before_commit={seq_before_commit}, tip={tip_after_commit})"
        );
        assert!(
            frames_visible.is_some(),
            "committed R2 door frame {door_seq} must not be evicted behind skip_unread watermark \
             (frames_for={frames_visible:?}, tip={tip_after_commit})"
        );
    });
}

/// PR #713 R1 P0 #1b (cross-root L1 vs L2 late R1 door frame + `RootRing` monotonicity):
/// An in-flight R1 door that captured `R1`'s root identity and allocated `seq_r1`
/// before `R1 -> R2` replacement MUST NOT corrupt `RootRing` monotonicity or
/// rewind `WatchState` back onto `R1` after `R2` has been adopted (even when `R2`
/// settled identical content and did not advance `ring.seq` past `seq_r1`).
#[cfg(unix)]
#[test]
fn pr713_r1_p0_cross_root_late_r1_door_cannot_corrupt_ring_or_rewind_watch() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();

    // Start an R1 write door under R1's flock (L1): settle captures R1's root_id
    // and allocates seq_r1 before R1 -> R2 replacement.
    let cache_r1 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r1);
    let r1_lock = fs::WriteLock::acquire(&ws_root).unwrap();
    let door_r1 = DoorPlane::published(&registry, &ws_root, &ring, &cache_r1);
    let head_r1 = door_r1.chain_head().expect("R1 chain_head");
    let r1_before = Root(head_r1.0.clone());
    let r1_after = Root(format!("{}-r1-late", head_r1.0));
    let seq_r1 = wire_serve::seq::SeqSink::allocate(&door_r1, &r1_before, &r1_after, &[]);

    // Replace R1 -> R2 with IDENTICAL bytes so R2 settles unchanged content
    // without advancing `ring.seq` past `seq_r1`. Keep `r1_lock` alive on R1.old (L1).
    if let Some(feed) = registry.live_feed(&ws_root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }
    let moved = ws_root.0.with_file_name("ws-l1-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();

    assert!(registry.retire_if_published_root_invalid(&ws_root.0));
    let prep = ring
        .prepare_unvouchable_unquiesced(&ws_root, &registry)
        .expect("R2 unquiesced prep adopts R2");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    let r2_watch_root = ring.watch_root().unwrap();
    assert_eq!(r2_watch_root, r1_before);

    // Late R1 door finishes on R1.old and calls `committed` -> `WorkspaceRing::record`.
    let late_frame = wire_serve::write::assemble_delta(
        seq_r1,
        r1_before.clone(),
        r1_after.clone(),
        Some("late-r1-door".to_owned()),
        None,
        Vec::new(),
    );
    wire_serve::seq::SeqSink::committed(&door_r1, &late_frame);
    drop(r1_lock);

    assert_eq!(
        ring.watch_root(),
        Some(r2_watch_root),
        "late R1 door must NOT rewind WatchState back onto R1_after"
    );
    assert!(
        !ring.frames_after(0).iter().any(|f| f.delta.seq == seq_r1),
        "late R1 door frame seq {seq_r1} must be dropped after R2 adoption"
    );

    // Also verify `RootRing::advance` drops any frame behind `evicted` / `back.seq()`.
    let skipped_seq = ring.state_to_push().ring.skip_unread();
    assert!(skipped_seq > seq_r1);
    wire_serve::seq::SeqSink::committed(&*ring, &late_frame);
    assert_eq!(
        ring.seq(),
        skipped_seq,
        "RootRing::advance must never rewind ring.seq behind evicted watermark"
    );
    assert!(
        ring.frames_after(0).is_empty(),
        "RootRing::advance must drop stale frame behind evicted watermark"
    );
}

/// PR #713 R1 P1 #2 (adversarial, correctness, data-integrity, reliability):
/// (A) After normal `R1 -> R2` recovery warms healthy `(Cache(R2), Feed(R2))`,
/// `probe_subscribed_vouch` must NOT return `Vouched` while `ring.root_id` still
/// holds `I1`, and steady-state `cycle_now` must update `ring.root_id` so handover
/// (`prepare_subscribed_rings_unquiesced` -> `flush_detect`) never wedges permanently.
/// (B) `sync_baseline_silent` advancing a primed ring onto `R2` must also update
/// `ring.root_id` so subsequent `flush_detect` succeeds.
#[cfg(unix)]
#[test]
fn pr713_r1_p1_2_normal_r2_recovery_and_sync_baseline_do_not_wedge_handover() {
    // Part A1: healthy Cache(R2)+Feed(R2) warmed by ordinary reader (before cycle_now)
    // -> probe_subscribed_vouch must route to NeedsUnquiescedFloor, and handover
    // prepare + flush_detect must succeed instead of wedging on I2 != I1.
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();

    // Replace R1 -> R2 and let ordinary traffic warm healthy (Cache(R2), Feed(R2)).
    let moved = ws_root.0.with_file_name("ws-p1-2a-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 1)).unwrap();

    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let cache_r2 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r2);

    let probe = registry.probe_subscribed_vouch(&ws_root.0, Duration::from_secs(2));
    assert_ne!(
        probe,
        crate::feed::VouchProbe::Vouched,
        "probe_subscribed_vouch must NOT answer Vouched while primed ring root_id is still I1"
    );

    let prepared = registry
        .prepare_subscribed_rings_unquiesced()
        .expect("prepare_subscribed_rings_unquiesced must reconcile I1 -> I2");
    let flushed =
        registry.flush_subscribed_rings(Instant::now() + Duration::from_secs(2), &prepared);
    assert!(
        flushed.is_ok(),
        "quiesced flush_subscribed_rings must succeed after prepare (got {flushed:?})"
    );

    // Part A2: steady-state cycle_now after R1 -> R2 updates root_id so flush_detect succeeds.
    let moved2 = ws_root.0.with_file_name("ws-p1-2a2-old");
    std::fs::rename(&ws_root.0, &moved2).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 2)).unwrap();
    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let _ = ring
        .cycle_now(&ws_root, &registry)
        .expect("steady-state cycle_now recovers onto R3");
    ring.flush_detect(&ws_root, &registry, Duration::from_secs(2))
        .expect("flush_detect must succeed after steady-state cycle_now updated root_id");

    // Part B: sync_baseline_silent updates root_id when adopting replacement root.
    let moved3 = ws_root.0.with_file_name("ws-p1-2b-old");
    std::fs::rename(&ws_root.0, &moved3).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 3)).unwrap();
    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let synced = ring
        .sync_baseline_silent(&ws_root, &registry, None, Duration::from_secs(2))
        .expect("sync_baseline_silent adopts replacement root");
    assert!(matches!(synced, SyncOutcome::Matched(_)), "{synced:?}");
    ring.flush_detect(&ws_root, &registry, Duration::from_secs(2))
        .expect("flush_detect must succeed after sync_baseline_silent updated root_id");
}

/// PR #713 R1 P1 #3 (adversarial, correctness, data-integrity, reliability):
/// `prime_beside` must NEVER fall back to live disk `dir_identity` when
/// `domain_cache` retires and returns a detached `Cache(R1)`, which would stamp
/// `state.root_id = Some(I2)` onto an `R1` watch baseline.
#[cfg(unix)]
#[test]
fn pr713_r1_p1_3_prime_beside_never_stamps_r2_root_id_onto_r1_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());

    // Warm Engine(R1) and published Cache(R1) on R1; leave ring UNPRIMED.
    registry.warm_or_build(&ws_root.0).unwrap();
    let cache_r1 = registry.domain_cache(&ws_root.0);
    let root_r1 = observe(&registry, &ws_root, &cache_r1);
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    assert!(ring.watch_root().is_none(), "precondition: ring unprimed");

    // Replace R1 -> R2 with DIFFERENT content while Engine(R1) + Cache(R1) are
    // still in the registry maps (suppressing immediate root_lost drop).
    if let Some(feed) = registry.live_feed(&ws_root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }
    let moved = ws_root.0.with_file_name("ws-p1-3-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 99)).unwrap();
    let root_r2 = Root(fs::domain_snapshot(&ws_root).unwrap().1.0);
    assert_ne!(root_r2, root_r1);

    let primed = ring
        .prime_beside(&ws_root, &registry)
        .expect("prime_beside must recover onto R2 rather than mislabeling R1 as I2");
    assert_eq!(
        primed, root_r2,
        "prime_beside must prime onto R2's root, never R1's detached cache stamped with I2"
    );
    ring.flush_detect(&ws_root, &registry, Duration::from_secs(2))
        .expect("flush_detect must succeed on R2 after prime_beside");
}

/// PR #713 R1 P1 #4 (adversarial, data-integrity):
/// When a concurrent live `R2` write door settles onto `R2` and opens a live `R2`
/// hole before `prepare_unvouchable_unquiesced` takes `.meridian/write.lock`,
/// `settle` must atomically adopt `state.root_id = Some(I2)` so `prepare_unvouchable_unquiesced`
/// drains the live `R2` hole honestly instead of failing `I2 != I1` and wiping it
/// with `skip_unread()` on retry.
#[cfg(unix)]
#[test]
fn pr713_r1_p1_4_concurrent_r2_door_hole_during_prep_is_drained_never_wiped() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();
    assert!(!ring.has_untold() && !ring.has_debt());

    // Replace R1 -> R2 with BURST (> SETTLE_MAX_MOVERS) files so R2's write door
    // settle reserves a live R2 hole in `state.holes`.
    let moved = ws_root.0.with_file_name("ws-p1-4-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(ws_root.0.join("burst")).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 1)).unwrap();
    for i in 0..BURST {
        let rel = format!("burst/n{i:02}.md");
        std::fs::write(ws_root.0.join(&rel), body(&rel, 0)).unwrap();
    }

    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let cache_r2 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r2);

    // Live R2 write door runs `chain_head()` under R2's `.meridian/write.lock`,
    // reserving a live R2 hole.
    {
        let _flock = fs::WriteLock::acquire(&ws_root).unwrap();
        let door_r2 = DoorPlane::published(&registry, &ws_root, &ring, &cache_r2);
        door_r2.chain_head().expect("R2 door settle succeeds");
    }
    assert!(ring.has_untold(), "precondition: live R2 hole reserved");
    let hole_seq = ring.seq();

    // Now `prepare_unvouchable_unquiesced` runs: it MUST drain the live R2 hole
    // honestly rather than rejecting I2 != I1 or wiping it with `skip_unread()`.
    let prep = ring
        .prepare_unvouchable_unquiesced(&ws_root, &registry)
        .expect("prepare_unvouchable_unquiesced must drain live R2 hole, never fail/wipe it");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    assert!(!ring.has_untold(), "live R2 hole drained");
    assert!(
        !ring.state().ring.lost_after(hole_seq - 1),
        "live R2 hole seq {hole_seq} must NOT be wiped behind evicted watermark"
    );
    let frames = ring.frames_for(hole_seq - 1);
    assert!(
        frames
            .as_ref()
            .is_some_and(|fs| fs.iter().any(|f| f.delta.seq == hole_seq)),
        "live R2 hole seq {hole_seq} must be told as a frame (got {frames:?})"
    );
}

/// PR #713 R1 older P1 (adversarial, correctness, data-integrity):
/// Steady-state `cycle` / `drain_counted` (`drain_inner` with `checked = None`)
/// MUST check `RingState::root_id` against live disk and refuse to drain `R1`
/// holes or `R1` hook debt off `R2`'s disk.
#[cfg(unix)]
#[test]
fn pr713_r1_older_p1_cycle_drain_counted_never_drains_r1_debt_off_r2() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "precondition: R1 debt pending");
    let seq_before = world.ring.seq();

    replace_root_with_r2_returning_theirs(&world, "cycle-drain-r1", &numbered);

    let told = world.ring.drain(&world.root, None, false);
    assert!(!told, "steady-state drain must not emit cross-root frame");
    let frames = world.ring.frames_after(seq_before);
    assert!(
        frames.is_empty(),
        "steady-state drain must emit ZERO cross-root frames (got {frames:?})"
    );
    assert_eq!(
        intents(&frames),
        0,
        "steady-state drain must fire ZERO R1 hook intents off R2 disk"
    );
    assert!(
        world.ring.has_debt(),
        "steady-state drain must leave dead R1 debt untouched (not settled off R2)"
    );
}

/// PR #692 R2 P1 #1 (3/3): when a domain-config rescope commit collapses
/// departing members into `frame.rescope` (not `frame.delta.files`) and falls
/// back to `RecordMoves::Blind` / `follow_blind`, `record()` and `take_scope`
/// must clear/prune the out-of-scope debt rather than stranding it and wedging
/// every subsequent pre-handover flush with `WorkspaceBusy`.
#[test]
fn pr692_r2_1_blind_rescope_and_take_scope_prune_departing_debt_without_wedging_handover() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/x.md";
    std::fs::write(world.root.0.join(target), card("todo")).unwrap();
    world.fresh_ring();
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves `tasks/x.md` `todo -> review`, overtaken on disk so
    // `tasks/x.md` lands in `watch.debt`.
    std::fs::write(world.root.0.join(target), card("review")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(world.root.0.join(target), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/x.md in watch.debt");

    // Land `meridian/domain.md` ignoring `tasks/x.md` and record it through
    // the blind fallback (`evidence == None`) with `frame.rescope` set and
    // `tasks/x.md` omitted from `frame.delta.files` (collapsed into rescope).
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
    std::fs::write(
        world.root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
        "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n",
    )
    .unwrap();
    let after_root = disk(&world);
    let commit_seq =
        wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
    let mut frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
            change: wire::FileChange::Created,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(
                &world,
                fs::domain::DOMAIN_CONFIG_PATH,
            ))),
            nodes: Vec::new(),
        }],
    );
    frame.rescope = Some(wire::Rescope {
        cause: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
        unattested: 1,
        attested: 0,
    });

    let root_id = world.ring.test_root_id();
    world.ring.record(
        &world.root,
        Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
        Vec::new(),
        &BTreeMap::new(),
        root_id,
        &mut frame,
    );

    let prep = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect("handover prepare must not wedge after blind rescope");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    world
        .ring
        .flush_detect_prewalked(&world.root, &world.registry, Duration::from_secs(10))
        .expect("handover flush must not wedge after blind rescope");
    assert!(
        !world.ring.has_debt(),
        "blind rescope + take_scope must not strand out-of-scope debt"
    );
}

/// PR #692 R2 P1 #3 (1/3): `flush_drain_only` runs exclusively for
/// `prepared.skipped_io` workspaces; when `watch.debt` cannot settle because
/// disk bytes moved or are unreadable (no open holes, no deadline, no retryable
/// `pin_bytes` fault), it must return `IoError` (degraded handover for that
/// workspace) rather than `WorkspaceBusy` (which aborts daemon succession for
/// all healthy workspaces).
#[test]
fn pr692_r2_3_flush_drain_only_does_not_busy_wedge_on_unreadable_skipped_io_debt() {
    let mut world = World::new(false);
    arm_hook(&world);
    world.fresh_ring();
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    // Overwrite `THEIRS` so disk bytes disagree with `watch.behind[THEIRS]`:
    // `Behind::read` cannot match `watch.behind` without a disk reconcile.
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "debt pending with disk-moved bytes");

    let err = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10))
        .expect_err("skipped_io unreadable/disk-moved debt must report degraded IoError");
    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "flush_drain_only must return IoError (not WorkspaceBusy) on unreadable/disk-moved skipped_io debt, got {err:?}"
    );
}

/// PR #716 R1 P1 #1 (3/3): when a domain-config rescope commit falls back to
/// `RecordMoves::Blind { rescoped: true }`, `collect_record_debt_targets` must
/// populate `departing` with `watch.behind_leaf(path)` for every live debt path
/// so `evaluate_record_debt` evaluates verified `O_NOFOLLOW` disk bytes and
/// attaches armed hook effects before clearing — for BOTH departing and
/// untouched still-in-scope readable debt.
#[test]
fn pr716_r1_1_blind_rescope_evaluates_readable_departing_and_in_scope_debt_hooks() {
    let mut world = World::new(false);
    arm_hook(&world);
    let departing_path = "tasks/x.md";
    let staying_path = "tasks/y.md";
    std::fs::write(world.root.0.join(departing_path), card("todo")).unwrap();
    std::fs::write(world.root.0.join(staying_path), card("todo")).unwrap();
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    // Outside burst moves both `tasks/x.md` and `tasks/y.md` `todo -> review`.
    let review_body = card("review");
    std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
    std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    // Clear both on disk and drain past `LATE_WAITS` -> both in `watch.debt`.
    std::fs::write(world.root.0.join(departing_path), "").unwrap();
    std::fs::write(world.root.0.join(staying_path), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "both tasks in watch.debt");

    // Restore both on disk matching `watch.behind`, then record a rescope
    // ignoring only `tasks/x.md` via `RecordMoves::Blind { rescoped: true }`.
    std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
    std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
    std::fs::write(
        world.root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
        "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n",
    )
    .unwrap();
    let after_root = disk(&world);
    let commit_seq =
        wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
    let mut frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
            change: wire::FileChange::Created,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(
                &world,
                fs::domain::DOMAIN_CONFIG_PATH,
            ))),
            nodes: Vec::new(),
        }],
    );
    frame.rescope = Some(wire::Rescope {
        cause: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
        unattested: 1,
        attested: 0,
    });

    let root_id = world.ring.test_root_id();
    world.ring.record(
        &world.root,
        Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
        Vec::new(),
        &BTreeMap::new(),
        root_id,
        &mut frame,
    );

    assert!(
        !world.ring.has_debt(),
        "blind rescope clears all evaluated debt"
    );
    let frames = receive(&world, "716-r1-1 blind rescope hooks", &root, seq);
    assert_eq!(
        intents(&frames),
        2,
        "blind rescope must fire armed hooks for BOTH departing tasks/x.md and untouched tasks/y.md"
    );
}

/// PR #716 R1 P1 #2 (1/3): when `Behind::read` fails in `prepare_snapshot` /
/// `retention.retain` (or hits a transient `read_verified` I/O error),
/// `drain_inner` must set `retryable_debt_fault = true` so `flush_drain_only`
/// refuses `WorkspaceBusy` instead of downgrading to `IoError` and letting
/// handover drop live unsettled debt.
#[test]
fn pr716_r1_2_flush_drain_only_refuses_busy_on_retention_retain_failure() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "debt pending");

    // Restore returning bytes so disk matches `watch.behind`, then inject a
    // transient `retention.retain` failure inside `Behind::read`.
    std::fs::write(&theirs, &numbered).unwrap();
    read(&world);
    backing.fail_retain.store(true, Ordering::SeqCst);

    let err = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10))
        .expect_err("flush_drain_only must refuse WorkspaceBusy on retention.retain failure");
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "flush_drain_only must return WorkspaceBusy (not IoError) on retention failure, got {err:?}"
    );
    assert!(world.ring.has_debt(), "debt preserved for retry");
}

/// PR #716 R2 P1 #1 (`ring.rs:4119-4120`): under `RecordMoves::Blind { rescoped: true }`,
/// `evaluate_record_debt` fires `v0->v1` hooks for untouched still-in-scope debt paths and
/// `apply_record_debt` clears the debt. If `v1` is not absorbed into `watch.watcher`, then:
/// - a later ordinary outside edit `v1->v2` (still `status: review`) compares `v0->v2` and
///   fires the `todo->review` hook a SECOND time (double-fire); and
/// - a later ordinary outside revert `v1->v0` compares `v0->v0` and drops its hook.
#[test]
fn pr716_r2_1_blind_rescope_absorbs_settled_v1_no_double_fire_or_dropped_revert() {
    // Sub-case A: v0 (todo) -> v1 (review) settled on blind rescope, then ordinary outside
    // edit v1 -> v2 (still status: review, body line added) must NOT fire todo->review twice.
    {
        let mut world = World::new(false);
        arm_hook(&world);
        let departing_path = "tasks/x.md";
        let staying_path = "tasks/y.md";
        std::fs::write(world.root.0.join(departing_path), card("todo")).unwrap();
        std::fs::write(world.root.0.join(staying_path), card("todo")).unwrap();
        world.fresh_ring();
        let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

        let review_body = card("review");
        std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
        std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
        land_burst(&mut world);
        world.put_at("notes/b.md", 0).unwrap();

        std::fs::write(world.root.0.join(departing_path), "").unwrap();
        std::fs::write(world.root.0.join(staying_path), "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "both tasks in watch.debt");

        // Restore v1 bytes and commit a blind rescope ignoring only tasks/x.md.
        std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
        std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
        let before_root = world.ring.state().watch.root().unwrap().clone();
        std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
        std::fs::write(
            world.root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
            "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n",
        )
        .unwrap();
        let after_root = disk(&world);
        let commit_seq =
            wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
        let mut frame = wire_serve::write::assemble_delta(
            commit_seq,
            before_root,
            after_root,
            Some(alice()),
            None,
            vec![wire::DeltaFile {
                path: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
                change: wire::FileChange::Created,
                from_path: None,
                file_rev_before: None,
                file_rev_after: Some(wire::NodeRev(rev_on_disk(
                    &world,
                    fs::domain::DOMAIN_CONFIG_PATH,
                ))),
                nodes: Vec::new(),
            }],
        );
        frame.rescope = Some(wire::Rescope {
            cause: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
            unattested: 1,
            attested: 0,
        });
        let root_id = world.ring.test_root_id();
        world.ring.record(
            &world.root,
            Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
            Vec::new(),
            &BTreeMap::new(),
            root_id,
            &mut frame,
        );
        assert!(
            !world.ring.has_debt(),
            "blind rescope clears evaluated debt"
        );

        // Ordinary outside edit v1 -> v2 on untouched staying_path (still status: review).
        let review_v2 = format!("{review_body}\nextra body line\n");
        std::fs::write(world.root.0.join(staying_path), &review_v2).unwrap();
        read(&world);
        world.ring.cycle_now(&world.root, &world.registry).unwrap();

        let frames = receive(&world, "716-r2-1 double-fire check", &root, seq);
        assert_eq!(
            intents(&frames),
            2,
            "v1->v2 body-only edit on staying tasks/y.md must not fire todo->review a second time (expected 2 total: x.md once + y.md once)"
        );
    }
}

/// PR #716 R2 P1 #1b (`ring.rs:4119-4120`, revert-drop arm): under
/// `RecordMoves::Blind { rescoped: true }`, after `v0 (todo) -> v1 (review)`
/// settles for untouched staying `tasks/y.md`, a later ordinary outside revert
/// `v1 (review) -> v0 (todo)` must fire the status-change hook (not compare
/// stale `watch.watcher = v0` against `v0` and drop the hook).
#[test]
fn pr716_r2_1b_blind_rescope_absorbs_settled_v1_revert_does_not_drop_hook() {
    {
        const ANY_STATUS_HOOK: &str = r#"---
tags: [type/rule, rules/hook]
id: task.status-change
kind: hook
severity: info
paths: ["tasks/*.md"]
caps:  [proto.send]
budget: { steps: 10000, mem: 4194304 }
how:
  route: { info: channel-review }
---

```starlark
def on_change(event):
    for delta in event.changes:
        if delta.kind == "frontmatter" and delta.key == "status":
            return intent(
                action = "notify",
                target = event.facts.fm.get("reviewer"),
                severity = "info",
                payload = "status changed to " + str(delta.new),
                receipt = receipt_addr(event.file, event.fingerprint_after),
            )
```
"#;
        use policy::armed::{ArmRequest, ArmRoot, Mode};
        use policy::{PageRef, RuleId, RuleIndex, ScopeLayer, page_rev};

        let mut world = World::new(false);
        let index = RuleIndex::discover([PageRef {
            layer: ScopeLayer::Workspace,
            page: "status-change.md",
            bytes: ANY_STATUS_HOOK,
        }]);
        let artifact = policy::armed::arm(
            &index,
            &ArmRoot::parse(".").unwrap(),
            [ArmRequest {
                id: RuleId::parse("task.status-change").unwrap(),
                mode: Mode::Armed,
                attested_rev: page_rev(ANY_STATUS_HOOK),
            }],
            &BTreeMap::from([("status-change.md".to_owned(), ANY_STATUS_HOOK.to_owned())]),
            policy::CheckLimits::default(),
        )
        .unwrap();
        let departing_path = "tasks/x.md";
        let staying_path = "tasks/y.md";
        for (rel, text) in [
            ("status-change.md", ANY_STATUS_HOOK),
            (departing_path, &card("todo")),
            (staying_path, &card("todo")),
            (policy::armed::ARMED_RULES_PATH, &artifact.render()),
            (fs::domain::ATTESTED_MARKER_PATH, ""),
        ] {
            let path = world.root.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        world.fresh_ring();
        let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

        let review_body = card("review");
        std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
        std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
        land_burst(&mut world);
        world.put_at("notes/b.md", 0).unwrap();

        std::fs::write(world.root.0.join(departing_path), "").unwrap();
        std::fs::write(world.root.0.join(staying_path), "").unwrap();
        for _ in 0..=LATE_WAITS {
            world.ring.drain(&world.root, None, false);
        }
        assert!(world.ring.has_debt(), "both tasks in watch.debt");

        std::fs::write(world.root.0.join(departing_path), &review_body).unwrap();
        std::fs::write(world.root.0.join(staying_path), &review_body).unwrap();
        let before_root = world.ring.state().watch.root().unwrap().clone();
        std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
        std::fs::write(
            world.root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
            "---\nignore:\n  - \"tasks/x.md\"\n---\n# Domain\n",
        )
        .unwrap();
        let after_root = disk(&world);
        let commit_seq =
            wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
        let mut frame = wire_serve::write::assemble_delta(
            commit_seq,
            before_root,
            after_root,
            Some(alice()),
            None,
            vec![wire::DeltaFile {
                path: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
                change: wire::FileChange::Created,
                from_path: None,
                file_rev_before: None,
                file_rev_after: Some(wire::NodeRev(rev_on_disk(
                    &world,
                    fs::domain::DOMAIN_CONFIG_PATH,
                ))),
                nodes: Vec::new(),
            }],
        );
        frame.rescope = Some(wire::Rescope {
            cause: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
            unattested: 1,
            attested: 0,
        });
        let root_id = world.ring.test_root_id();
        world.ring.record(
            &world.root,
            Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
            Vec::new(),
            &BTreeMap::new(),
            root_id,
            &mut frame,
        );
        assert!(
            !world.ring.has_debt(),
            "blind rescope clears evaluated debt"
        );

        // Ordinary outside revert v1 (review) -> v0 (todo) on untouched staying_path.
        std::fs::write(world.root.0.join(staying_path), card("todo")).unwrap();
        read(&world);
        world.ring.cycle_now(&world.root, &world.registry).unwrap();

        let frames = receive(&world, "716-r2-1 revert-drop check", &root, seq);
        assert_eq!(
            intents(&frames),
            3,
            "v1->v0 revert on staying tasks/y.md must fire status-change hook (expected 3 total: x.md todo->review + y.md todo->review + y.md review->todo)"
        );
    }
}

/// PR #716 R2 P2 (`ring.rs:3120`): under non-rescoped `RecordMoves::Blind { rescoped: false }`,
/// when a door edits a debt path from `v1` (`review`) to `v2` (`review` + body line) with
/// `pre_commit[path] = v1`, `record()` fires `v0->v1` hooks and clears debt; it must also
/// absorb `v1` into `watch.watcher` before `follow_blind` overwrites `watch.behind[path]`
/// with `[0; 32]`, so the next cycle compares `v1->v2` instead of `v0->v2` (no double-fire).
#[test]
fn pr716_r2_p2_non_rescoped_blind_absorbs_settled_v1_no_double_fire() {
    let mut world = World::new(false);
    arm_hook(&world);
    let target = "tasks/y.md";
    std::fs::write(world.root.0.join(target), card("todo")).unwrap();
    world.fresh_ring();
    let (root, seq) = world.ring.prime(&world.root, &world.registry).unwrap();

    let v1 = card("review");
    std::fs::write(world.root.0.join(target), &v1).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    std::fs::write(world.root.0.join(target), "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "tasks/y.md in watch.debt");

    // Door commits v1 -> v2 (still status: review) via non-rescoped Blind fallback,
    // handing pre_commit = v1.
    let v2 = format!("{v1}\ndoor body line\n");
    let before_root = world.ring.state().watch.root().unwrap().clone();
    std::fs::write(world.root.0.join(target), &v2).unwrap();
    let after_root = disk(&world);
    let commit_seq =
        wire_serve::seq::SeqSink::allocate(&*world.ring, &before_root, &after_root, &[]);
    let mut frame = wire_serve::write::assemble_delta(
        commit_seq,
        before_root,
        after_root,
        Some(alice()),
        None,
        vec![wire::DeltaFile {
            path: wire::Path(target.to_owned()),
            change: wire::FileChange::Modified,
            from_path: None,
            file_rev_before: None,
            file_rev_after: Some(wire::NodeRev(rev_on_disk(&world, target))),
            nodes: Vec::new(),
        }],
    );
    let pre_commit = BTreeMap::from([(target.to_owned(), v1.as_bytes().to_vec())]);
    let root_id = world.ring.test_root_id();
    world.ring.record(
        &world.root,
        Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
        Vec::new(),
        &pre_commit,
        root_id,
        &mut frame,
    );
    assert!(!world.ring.has_debt(), "non-rescoped blind clears debt");

    // Subsequent outside body-only edit v2 -> v3 (still status: review):
    // if watch.watcher stayed at v0 (todo), cycle_now compares v0->v3 and
    // fires todo->review a second time.
    let v3 = format!("{v1}\noutside body line\n");
    std::fs::write(world.root.0.join(target), &v3).unwrap();
    read(&world);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = receive(&world, "716-r2-p2 non-rescoped blind", &root, seq);
    assert_eq!(
        intents(&frames),
        1,
        "non-rescoped blind follow must absorb v1 before follow_blind so next outside edit does not re-fire todo->review"
    );
}

/// PR #716 R2 P1 #2 (`watch.rs:1182`): `flush_drain_only` must NOT return
/// `WorkspaceBusy` (aborting daemon handover) when `Behind::read_with_fault`
/// hits a LASTING `retention.retain` error (`StorageFull`/`ENOSPC`, `InvalidData`,
/// `EIO`, `EACCES`, `EROFS`); it must classify lasting errors as non-retryable
/// and return degraded `IoError`.
#[test]
fn pr716_r2_2_flush_drain_only_does_not_busy_wedge_on_lasting_retain_error() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, card("review")).unwrap();
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "debt pending");

    std::fs::write(&theirs, &numbered).unwrap();
    read(&world);
    backing.lasting_retain.store(true, Ordering::SeqCst);

    let err = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10))
        .expect_err("lasting retain error must report degraded IoError");
    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "flush_drain_only must return IoError (not WorkspaceBusy) on lasting ENOSPC retain failure, got {err:?}"
    );
}

/// PR #716 R2 P1 #3a (`ring.rs:1383-1384`): when a non-debt lagging path in
/// `watch.behind` hits a transient retain fault while live debt settles and
/// clears (`state.watch.has_debt() == false`), `flush_drain_only` must succeed
/// (`Ok(_)`) instead of refusing `WorkspaceBusy`.
#[test]
fn pr716_r2_3a_flush_drain_only_ignores_non_debt_behind_fault_when_no_debt_remains() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    // Move THEIRS (creates debt) AND create a brand-new file `notes/non-debt.md`
    // (`before == None` -> lands in `watch.behind` ONLY, never in `watch.debt`).
    let theirs = world.root.0.join(THEIRS);
    let non_debt = world.root.0.join("notes/non-debt.md");
    let non_debt_body = "# Non-Debt Lagging\n\nbody\n";
    std::fs::write(&theirs, card("review")).unwrap();
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&non_debt, non_debt_body).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    // Overwrite both on disk and drain past LATE_WAITS:
    // THEIRS -> watch.debt + watch.behind; notes/non-debt.md -> watch.behind ONLY.
    std::fs::write(&theirs, "").unwrap();
    std::fs::write(&non_debt, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    // Restore both on disk, inject transient retain fault ONLY for non-debt body.
    std::fs::write(&theirs, &numbered).unwrap();
    std::fs::write(&non_debt, non_debt_body).unwrap();
    read(&world);
    *backing.fail_retain_matching.lock().unwrap() = Some(non_debt_body.as_bytes().to_vec());

    let res = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10));
    assert!(
        res.is_ok(),
        "flush_drain_only must succeed once live debt clears, even when a non-debt behind path hits a transient fault; got {res:?}"
    );
    assert!(!world.ring.has_debt(), "live debt cleared");
}

/// PR #716 R2 P1 #3b (`ring.rs:1383-1384`): when live debt is disk-moved /
/// unreadable (`IoError`) and ONLY a separate non-debt `watch.behind` path hits
/// a transient retain fault, `flush_drain_only` must return `IoError` (not
/// `WorkspaceBusy`) because fault tracking is per-path and gated on live debt.
#[test]
fn pr716_r2_3b_flush_drain_only_returns_io_error_when_debt_unreadable_and_only_non_debt_faults() {
    let mut world = World::new(false);
    let backing = Arc::new(FailPinBacking::default());
    let _ = world.sub.take();
    world.ring = Arc::new(WorkspaceRing::with_retention(
        &world.root,
        backing.clone() as Arc<dyn model::bytes::ByteRetention>,
    ));
    world.sub = Some(world.ring.subscribe());
    arm_hook(&world);
    let _ = world.ring.prime(&world.root, &world.registry).unwrap();

    let theirs = world.root.0.join(THEIRS);
    let non_debt = world.root.0.join("notes/non-debt.md");
    let non_debt_body = "# Non-Debt Lagging\n\nbody\n";
    std::fs::write(&theirs, card("review")).unwrap();
    std::fs::write(&non_debt, non_debt_body).unwrap();
    land_burst(&mut world);
    world.put_at("notes/b.md", 0).unwrap();

    std::fs::write(&theirs, "").unwrap();
    std::fs::write(&non_debt, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "THEIRS in watch.debt");

    // Leave THEIRS disk-moved (`""`), restore ONLY non-debt path and inject
    // transient retain fault on that non-debt path.
    std::fs::write(&non_debt, non_debt_body).unwrap();
    read(&world);
    *backing.fail_retain_matching.lock().unwrap() = Some(non_debt_body.as_bytes().to_vec());

    let err = world
        .ring
        .flush_drain_only(&world.root, &world.registry, Duration::from_secs(10))
        .expect_err("unreadable debt must return degraded IoError");
    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "flush_drain_only must return IoError (not WorkspaceBusy) when only a non-debt behind path faulted, got {err:?}"
    );
}

// =========================================================================
// PR #713 R2 RED tests (HEAD=d188a061556d18054e27479ed6ab4c7bb0f293ab)
// =========================================================================

/// PR #713 R2 P0 #1 (`delta_sink.rs:294`, `ring.rs:3634,3710`):
/// (A) `RingSink::committed` must carry the `door_root_id` captured in
/// `RingSink::opening` so after `R1 -> R2` retires `Cache(R1)` from
/// `memo_root_ids`, a late `L1/R1` run commit cannot push an `R1` frame into
/// `R2`'s `RootRing` or rewind `R2`'s `WatchState`.
/// (B) `WorkspaceRing::record` must fail closed on Unix when `state.watch` is
/// primed and `door_root_id` is `None`.
#[cfg(unix)]
#[test]
fn pr713_r2_p0_1_ring_sink_committed_carries_root_id_and_record_fails_closed() {
    use run::executor::{CommitFacts, DeltaSink as _};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();

    // Open a run-plane RingSink on R1 under R1's flock (L1).
    let sink = crate::delta_sink::RingSink::new(&registry, &ws_root.0);
    sink.prepare(&ws_root).expect("R1 sink prepare");
    let r1_lock = fs::WriteLock::acquire(&ws_root).unwrap();
    let head_r1 = sink.opening(&ws_root, &["a.md"]).expect("R1 sink opening");
    let before_doc = fs::load(&ws_root, Path::new("a.md")).unwrap();

    // Replace R1 -> R2 with IDENTICAL bytes so R2 settles unchanged content
    // without advancing ring.seq; retire Cache(R1) from `memo_root_ids`.
    if let Some(feed) = registry.live_feed(&ws_root.0) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);
    }
    let moved = ws_root.0.with_file_name("ws-r2-p0-1-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();

    assert!(registry.retire_if_published_root_invalid(&ws_root.0));
    let prep = ring
        .prepare_unvouchable_unquiesced(&ws_root, &registry)
        .expect("R2 unquiesced prep adopts R2");
    assert_eq!(prep, UnquiescedPrep::Prepared);
    let r2_watch_root = ring.watch_root().unwrap();
    let seq_before = ring.seq();

    // Late R1 run commit finishes on R1.old and calls RingSink::committed.
    std::fs::write(moved.join("a.md"), body("a.md", 9)).unwrap();
    let after_doc = fs::load(&fs::WorkspaceRoot(moved.clone()), Path::new("a.md")).unwrap();
    let fields = BTreeMap::new();
    let facts = CommitFacts {
        page: "a.md",
        before: &before_doc,
        after: &after_doc,
        receipt_path: None,
        receipt_before: None,
        root_before: &head_r1,
        actor: "late-r1-run",
        now: None,
        fields: &fields,
    };
    sink.committed(&ws_root, &facts);
    drop(r1_lock);

    assert_eq!(
        ring.watch_root(),
        Some(r2_watch_root.clone()),
        "late R1 RingSink::committed must NOT rewind R2 WatchState"
    );
    assert!(
        ring.frames_after(seq_before).is_empty(),
        "late R1 RingSink::committed must NOT push an R1 frame into R2 RootRing (got {:?})",
        ring.frames_after(seq_before)
    );

    // Part B: direct WorkspaceRing::record with door_root_id = None on a primed
    // ring must fail closed on Unix.
    let seq_none = wire_serve::seq::SeqSink::allocate(
        &*ring,
        &r2_watch_root,
        &Root(format!("{}-none-door", r2_watch_root.0)),
        &[],
    );
    let mut none_frame = wire_serve::write::assemble_delta(
        seq_none,
        r2_watch_root.clone(),
        Root(format!("{}-none-door", r2_watch_root.0)),
        Some("none-door".to_owned()),
        None,
        Vec::new(),
    );
    ring.record(
        &ws_root,
        Follow::Whole(Err(Box::new(ErrorBody::new(ErrorCode::IoError)))),
        Vec::new(),
        &BTreeMap::new(),
        None,
        &mut none_frame,
    );
    assert_eq!(
        ring.watch_root(),
        Some(r2_watch_root),
        "record(door_root_id = None) on primed ring must fail closed (no watch rewind)"
    );
    assert!(
        !ring
            .frames_after(seq_before)
            .iter()
            .any(|f| f.delta.seq == seq_none),
        "record(door_root_id = None) on primed ring must fail closed (no ring push)"
    );
}

/// PR #713 R2 P0 #2 (`ring.rs:3630-3645, 4086-4170`):
/// (A) `WorkspaceRing::record` must check live disk identity against
/// `door_root_id`, rejecting a late `L1/R1` door as soon as live disk is `R2`
/// even while Phase 1 keeps `state.root_id = Some(I1)`.
/// (B) `WorkspaceRing::settle` (`None`/`ScopeOnly` arms) MUST return
/// `Err(WouldBlock)` if `state.root_id` cannot be adopted to `checked.root_id()`
/// instead of returning `Ok((head, checked))` with `state.root_id` stuck at
/// `I1` (which causes `record()` to silently DROP `R2`'s committed frame!).
#[cfg(unix)]
#[test]
fn pr713_r2_p0_2_record_live_disk_and_settle_refuses_unadopted_root_id() {
    // Part A: late L1/R1 door commits while disk is already R2 and state.root_id is still I1.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        ring.prime(&ws_root, &registry).unwrap();

        let cache_r1 = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache_r1);
        let r1_lock = fs::WriteLock::acquire(&ws_root).unwrap();
        let door_r1 = DoorPlane::published(&registry, &ws_root, &ring, &cache_r1);
        let head_r1 = door_r1.chain_head().expect("R1 chain_head");
        let r1_before = Root(head_r1.0.clone());
        let r1_after = Root(format!("{}-r1-phase1", head_r1.0));
        let seq_r1 = wire_serve::seq::SeqSink::allocate(&door_r1, &r1_before, &r1_after, &[]);

        // Replace R1 -> R2 on disk, leaving ring.state.root_id still at Some(I1) (Phase 1 window).
        let moved = ws_root.0.with_file_name("ws-r2-p0-2a-old");
        std::fs::rename(&ws_root.0, &moved).unwrap();
        std::fs::create_dir_all(&ws_root.0).unwrap();
        std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();

        let late_frame = wire_serve::write::assemble_delta(
            seq_r1,
            r1_before.clone(),
            r1_after,
            Some("late-r1-phase1".to_owned()),
            None,
            Vec::new(),
        );
        wire_serve::seq::SeqSink::committed(&door_r1, &late_frame);
        drop(r1_lock);

        assert_eq!(
            ring.watch_root(),
            Some(r1_before),
            "late R1 door must be rejected by live-disk check in record() even while state.root_id == I1"
        );
        assert!(
            !ring.frames_after(0).iter().any(|f| f.delta.seq == seq_r1),
            "late R1 door frame seq {seq_r1} must be rejected by live-disk check in record()"
        );
    }
}

/// PR #713 R2 P0 #2b (`ring.rs:4086-4170`):
/// `WorkspaceRing::settle` (`None`/`ScopeOnly` arms) MUST return
/// `Err(WouldBlock)` if `state.root_id` cannot be adopted to `checked.root_id()`
/// instead of returning `Ok((head, checked))` with `state.root_id` stuck at
/// `I1`, which causes `WorkspaceRing::record` to SILENTLY DROP the new root
/// `R2`'s committed frame!
#[cfg(unix)]
#[test]
fn pr713_r2_p0_2b_settle_refuses_unadopted_root_id_prevents_dropped_r2_frame() {
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        ring.prime(&ws_root, &registry).unwrap();
        let r1_root = ring.watch_root().unwrap();
        let i1 = ring.state().root_id;

        // Replace R1 -> R2 with IDENTICAL content so settle_behind returns None.
        let moved = ws_root.0.with_file_name("ws-r2-p0-2b-old");
        std::fs::rename(&ws_root.0, &moved).unwrap();
        std::fs::create_dir_all(&ws_root.0).unwrap();
        std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();
        let _ = registry.retire_if_published_root_invalid(&ws_root.0);
        let cache_r2 = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache_r2);

        // Hold Cache(R2)'s mutex so door_r2.chain_head() reads `baseline` at
        // settle()'s entry, then blocks in `lock_current` while watch moves off
        // `r1_root` (simulating a concurrent mutation before None-arm adoption).
        let (announced, resume) = ring.pause_next_door_observation();
        let (settle_res, r2_seq_dropped) = std::thread::scope(|scope| {
            let reg_ref = &registry;
            let ws_ref = &ws_root;
            let ring_ref = &ring;
            let cache_ref = &cache_r2;
            let handle = scope.spawn(move || {
                let _r2_lock = fs::WriteLock::acquire(ws_ref).unwrap();
                let door_r2 = DoorPlane::published(reg_ref, ws_ref, ring_ref, cache_ref);
                let head = door_r2.chain_head();
                match head {
                    Ok(h) => {
                        let r2_before = Root(h.0.clone());
                        let r2_after = Root(format!("{}-r2-committed", h.0));
                        let seq_r2 = wire_serve::seq::SeqSink::allocate(
                            &door_r2,
                            &r2_before,
                            &r2_after,
                            &[],
                        );
                        let r2_frame = wire_serve::write::assemble_delta(
                            seq_r2,
                            r2_before,
                            r2_after,
                            Some("r2-door".to_owned()),
                            None,
                            Vec::new(),
                        );
                        wire_serve::seq::SeqSink::committed(&door_r2, &r2_frame);
                        let present = ring_ref
                            .frames_after(0)
                            .iter()
                            .any(|f| f.delta.seq == seq_r2);
                        (Ok(h), Some((seq_r2, !present)))
                    }
                    Err(e) => (Err(e), None),
                }
            });
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            let cache_guard = cache_r2.lock().unwrap();
            resume.send(()).unwrap();
            // Let door_r2 read `baseline` in settle() and block on `cache_r2`.
            std::thread::sleep(Duration::from_millis(80));
            // Advance watch off `r1_root` while state.root_id remains I1.
            let moved_root = Root(format!("{}-concurrent-l1", r1_root.0));
            let seq_move = wire_serve::seq::SeqSink::allocate(&*ring, &r1_root, &moved_root, &[]);
            ring.advance(wire_serve::write::assemble_delta(
                seq_move,
                r1_root.clone(),
                moved_root,
                Some("concurrent-l1".to_owned()),
                None,
                Vec::new(),
            ));
            assert_eq!(ring.state().root_id, i1);
            drop(cache_guard);
            handle.join().unwrap()
        });

        assert!(
            settle_res.is_err(),
            "settle() None arm MUST return Err(WouldBlock) when state.root_id cannot adopt I2; \
             got Ok({settle_res:?}), state.root_id={:?}, r2_committed_frame_dropped={r2_seq_dropped:?}",
            ring.state().root_id
        );
        assert_eq!(
            settle_res.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

/// PR #713 R2 P1 #3 (`ring.rs:1535-1556, 1629-1653, 2624-2655`):
/// `prepare_unvouchable_unquiesced` (unlocked and locked quiet arms) and
/// `cycle_inner` must verify `state.watch.stands_at(&memo_root.0, &memo_scope)`
/// under the SAME `self.state()` lock that stamps `state.root_id = checked.root_id()`.
#[cfg(unix)]
#[test]
fn pr713_r2_p1_3_quiet_root_id_stamp_rechecks_stands_at_under_same_lock() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();
    let orig_root = ring.watch_root().unwrap();
    let i1 = ring.state().root_id;

    // Replace R1 -> R2 with identical bytes so baseline_at_published_memo matches.
    let moved = ws_root.0.with_file_name("ws-r2-p1-3-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();
    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let i2 = crate::feed::dir_identity(&ws_root.0).ok();
    assert_ne!(i1, i2);

    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *ring.pause_before_quiet_root_id_stamp.lock().unwrap() = Some((announce, resumed));

    let foreign_root = Root(format!("{}-foreign-moved", orig_root.0));
    let prep_res = std::thread::scope(|scope| {
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || ring_ref.prepare_unvouchable_unquiesced(ws_ref, reg_ref));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        // Move watch off `orig_root` between memo read and `self.state()` stamp.
        let seq = wire_serve::seq::SeqSink::allocate(&**ring_ref, &orig_root, &foreign_root, &[]);
        ring_ref.advance(wire_serve::write::assemble_delta(
            seq,
            orig_root.clone(),
            foreign_root.clone(),
            Some("concurrent-move".to_owned()),
            None,
            Vec::new(),
        ));
        resume.send(()).unwrap();
        handle.join().unwrap()
    });

    assert!(
        !(prep_res.is_ok()
            && ring.watch_root() == Some(foreign_root.clone())
            && ring.state().root_id == i2),
        "prepare_unvouchable_unquiesced MUST NOT stamp I2 onto a foreign moved baseline \
         (prep_res={prep_res:?}, watch_root={:?}, root_id={:?}, i2={i2:?})",
        ring.watch_root(),
        ring.state().root_id
    );
}

/// PR #713 R2 P1 #4 (`ring.rs:2868-3235`):
/// `drain_inner(checked = None)` must pin `snapshotted_root_id` /
/// `behind_root_id` when reading a hole or `behind` so that if `R1 -> R2`
/// completes (`state.root_id = Some(I2)` == live disk `I2`) while an abandoned
/// `R1` drain is paused off-lock, the abandoned `R1` drain returns
/// `RootReplaced` and NEVER mutates `R2`'s `RootRing`, `WatchState`, or debt.
#[cfg(unix)]
#[test]
fn pr713_r2_p1_4_drain_none_pins_snapshotted_root_id_across_r1_to_r2() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    let numbered = std::fs::read_to_string(&theirs).unwrap();
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(world.ring.has_debt(), "precondition: R1 debt pending");
    // Restore R1 returning bytes so Behind::read matches and evaluates R1 hook effects.
    std::fs::write(&theirs, &numbered).unwrap();

    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_before_debt_absorb.lock().unwrap() = Some((announce, resumed));

    let (outcome, r2_seq) = std::thread::scope(|scope| {
        let ring_ref = &world.ring;
        let ws_ref = &world.root;
        let handle =
            scope.spawn(move || ring_ref.drain_inner(ws_ref, None, false, None, None, None));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();

        // Replace R1 -> R2 and adopt R2 completely (`state.root_id = I2` == live disk `I2`).
        let moved = ws_ref.0.with_file_name("ws-r2-p1-4-old");
        std::fs::rename(&ws_ref.0, &moved).unwrap();
        std::fs::create_dir_all(&ws_ref.0).unwrap();
        std::fs::write(ws_ref.0.join("a.md"), body("a.md", 77)).unwrap();
        let _ = world.registry.retire_if_published_root_invalid(&ws_ref.0);
        // Abandon R1 debt under write.lock and adopt R2 via prepare_unvouchable_unquiesced.
        let _ = ring_ref.prepare_unvouchable_unquiesced(ws_ref, &world.registry);
        let prep = ring_ref
            .prepare_unvouchable_unquiesced(ws_ref, &world.registry)
            .expect("R2 adopted with state.root_id == I2");
        assert_eq!(prep, UnquiescedPrep::Prepared);
        assert_eq!(
            ring_ref.state().root_id,
            crate::feed::dir_identity(&ws_ref.0).ok()
        );
        let r2_seq = ring_ref.seq();

        resume.send(()).unwrap();
        (handle.join().unwrap(), r2_seq)
    });

    assert!(
        matches!(outcome, DrainOutcome::RootReplaced),
        "abandoned R1 drain_inner(None) must return DrainOutcome::RootReplaced after R1 -> R2 adoption"
    );
    let post_r2_frames = world.ring.frames_after(r2_seq);
    assert!(
        post_r2_frames.is_empty(),
        "abandoned R1 drain_inner(None) must emit ZERO frames onto R2's RootRing (got {post_r2_frames:?})"
    );
}

/// PR #713 R2 P2 #1 (`ring.rs:2059-2120`):
/// `sync_baseline_silent` fast path (`expected == Some(exp)`) must NOT return
/// `Ok(Matched)` with stale `state.root_id = Some(I1)` after an identical-content
/// `R1 -> R2` replacement before `Cache(R2)` has been observed.
#[cfg(unix)]
#[test]
fn pr713_r2_p2_1_sync_baseline_silent_fast_path_updates_root_id_on_unobserved_r2() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    let (root_0, _) = ring.prime(&ws_root, &registry).unwrap();
    let i1 = ring.state().root_id;

    // Replace R1 -> R2 with IDENTICAL content and retire Cache(R1) WITHOUT
    // observing Cache(R2) yet (`checked_obs == None` on fast path).
    let moved = ws_root.0.with_file_name("ws-r2-p2-1-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();
    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let i2 = crate::feed::dir_identity(&ws_root.0).ok();
    assert_ne!(i1, i2);

    let outcome = ring
        .sync_baseline_silent(&ws_root, &registry, Some(&root_0), Duration::from_secs(2))
        .expect("sync_baseline_silent(Some(&root_0)) succeeds on identical-content R2");
    assert_eq!(outcome, SyncOutcome::Matched(root_0));
    assert_eq!(
        ring.state().root_id,
        i2,
        "sync_baseline_silent fast path must update state.root_id to I2 even when Cache(R2) was unobserved"
    );
    ring.flush_detect(&ws_root, &registry, Duration::from_secs(2))
        .expect("flush_detect must succeed after sync_baseline_silent fast path");
}

/// PR #713 R2 P2 #2 (`ring.rs:3931`):
/// `reconcile_seen` must refuse unprimed rings and mismatched `state.root_id`
/// (never priming without `PrimeSnapshot` or walking the corpus under
/// `.meridian/write.lock`, and never reconciling `R2` onto an `I1` watch
/// without abandoning `I1` state).
#[cfg(unix)]
#[test]
fn pr713_r2_p2_2_reconcile_seen_rejects_unprimed_and_mismatched_root() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);

    // Part A: unprimed ring must NOT be primed via reconcile_seen.
    let cache_r1 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r1);
    let (seen_r1, checked_r1) = {
        let mut guard = registry
            .lock_published_memo(&ws_root.0, &cache_r1, None)
            .unwrap();
        let root = guard.overlay_root().unwrap();
        let raw = raw_observation_at(&guard, Root(root.0)).unwrap();
        (into_observation(raw), guard.into_checked())
    };
    let _ = ring
        .reconcile_seen(&ws_root, &seen_r1, &checked_r1)
        .unwrap();
    assert!(
        ring.watch_root().is_none() && ring.state().root_id.is_none(),
        "reconcile_seen must not prime an unprimed ring without PrimeSnapshot"
    );

    // Part B: primed on R1 (I1), then disk replaced to R2 (I2) with new content:
    // reconcile_seen with CheckedRoot(I2) must NOT reconcile onto an I1 watch.
    let _sub = registry.subscribe(&ws_root.0);
    let (root_r1, _) = ring.prime(&ws_root, &registry).unwrap();
    let moved = ws_root.0.with_file_name("ws-r2-p2-2-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("a.md"), body("a.md", 5)).unwrap();
    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
    let cache_r2 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r2);
    let (seen_r2, checked_r2) = {
        let mut guard = registry
            .lock_published_memo(&ws_root.0, &cache_r2, None)
            .unwrap();
        let root = guard.overlay_root().unwrap();
        let raw = raw_observation_at(&guard, Root(root.0)).unwrap();
        (into_observation(raw), guard.into_checked())
    };
    let told = ring
        .reconcile_seen(&ws_root, &seen_r2, &checked_r2)
        .unwrap();
    assert!(
        !told && ring.watch_root() == Some(root_r1),
        "reconcile_seen must reject mismatched root_id (I1 != I2) without mutating watch"
    );
}

/// PR #713 R2 P2 #3 (`ring.rs:2215`, `wire-serve/src/ring.rs:610`):
/// `WorkspaceRing::advance` must check `state.ring.seq_at_or_above(frame.delta.seq)`
/// BEFORE mutating `state.watch.follow_blind` so a stale/behind-evicted frame
/// never rewinds `WatchState` when `RootRing::advance` drops it.
#[test]
fn pr713_r2_p2_3_workspace_ring_advance_does_not_follow_blind_on_stale_seq() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    let (root_0, _) = ring.prime(&ws_root, &registry).unwrap();

    let stale_after = Root(format!("{}-stale-advance", root_0.0));
    let seq_1 = wire_serve::seq::SeqSink::allocate(&*ring, &root_0, &stale_after, &[]);
    let evicted_seq = ring.state_to_push().ring.skip_unread();
    assert!(evicted_seq >= seq_1);

    let stale_frame = wire_serve::write::assemble_delta(
        seq_1,
        root_0.clone(),
        stale_after,
        Some("stale-advance".to_owned()),
        None,
        Vec::new(),
    );
    ring.advance(stale_frame);

    assert_eq!(
        ring.watch_root(),
        Some(root_0),
        "WorkspaceRing::advance must NOT mutate WatchState via follow_blind when seq_at_or_above drops the frame"
    );
    assert!(
        ring.frames_after(0).is_empty(),
        "stale frame must not enter RootRing"
    );
}

/// PR #732 R1 P1 #1 (`ring.rs:3919` + `:3533`):
/// On an ORDINARY workspace (NO replaced workspace root), when an outside edit
/// races `wire_serve::watch::prime`'s `read_verified` on a mover so `prime`
/// returns `Ok(false)`, `cycle_locked(Work::Prime)` falls back to
/// `reconcile_seen`. Returning `Ok(false)` on an unprimed watch dead-codes
/// that fallback and makes `WorkspaceRing::prime()` fail with a spurious
/// `WorkspaceBusy` on an ordinary path.
#[test]
fn pr732_r1_p1_1_prime_succeeds_after_ordinary_mover_race_without_replaced_root() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);

    let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
    let (memo_announce, memo_announced) = std::sync::mpsc::channel();
    let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
    *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

    let prime_res = std::thread::scope(|scope| {
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

        // 1. PrimeSnapshot captured a.md = v0. Now write a.md = v1 and observe
        //    it into the published cache so `seen.leaves` has v1 != v0.
        snap_announced
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        std::fs::write(ws_ref.0.join("a.md"), body("a.md", 1)).unwrap();
        let cache = reg_ref.domain_cache(&ws_ref.0);
        let _ = observe(reg_ref, ws_ref, &cache);
        snap_resume.send(()).unwrap();

        // 2. Inside cycle_locked(Work::Prime), `seen` holds a.md = v1 while
        //    `snapshot` holds a.md = v0. Edit a.md = v2 on disk right before
        //    `wire_serve::watch::prime` runs `read_verified` (ordinary edit,
        //    NO replaced workspace root).
        memo_announced
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        std::fs::write(ws_ref.0.join("a.md"), body("a.md", 2)).unwrap();
        memo_resume.send(()).unwrap();

        handle.join().unwrap()
    });

    let (primed_root, _) = prime_res.expect(
        "WorkspaceRing::prime() must NOT fail with spurious WorkspaceBusy after an ordinary \
         mover race when reconcile_seen can prime from a verified disk snapshot",
    );
    assert_eq!(ring.watch_root(), Some(primed_root));
    #[cfg(unix)]
    assert_eq!(
        ring.state().root_id,
        crate::feed::dir_identity(&ws_root.0).ok(),
        "primed ring must stamp verified root_id after unprimed reconcile_seen fallback"
    );
}

/// PR #732 R1 P1 #2 (`ring.rs:4345`, `:3976`, `:4069`):
/// `state.watch.take_scope(...)` must NOT mutate `WatchState` (scope, rescopes)
/// or prune `watch.debt` BEFORE the `root_id` adoption guard refuses on a
/// mismatched root with open holes or pending debt.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr732_r1_p1_2_take_scope_does_not_mutate_watch_or_prune_debt_when_root_adoption_refused() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(
        world.ring.has_debt(),
        "precondition: R1 debt pending on THEIRS"
    );

    let i1 = world.ring.state().root_id;
    let orig_root = world.ring.watch_root().unwrap();
    let orig_scope = world.ring.state().watch.scope().cloned().unwrap();
    let orig_rescopes = world.ring.state().watch.rescopes();

    // Build a replacement workspace R2 (I2 != I1) with a new scope excluding THEIRS.
    let moved = world.root.0.with_file_name("ws-pr732-r1-p1-2-old");
    std::fs::rename(&world.root.0, &moved).unwrap();
    std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
    std::fs::write(
        world.root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
        format!("---\nignore:\n  - \"{THEIRS}\"\n---\n# Domain\n"),
    )
    .unwrap();
    let _ = world
        .registry
        .retire_if_published_root_invalid(&world.root.0);
    let cache_r2 = world.registry.domain_cache(&world.root.0);
    let _ = observe(&world.registry, &world.root, &cache_r2);
    let (scope_r2, checked_r2) = {
        let guard = world
            .registry
            .lock_published_memo(&world.root.0, &cache_r2, None)
            .unwrap();
        let scope = guard.overlay_scope().unwrap().clone();
        (scope, guard.into_checked())
    };
    assert_ne!(scope_r2, orig_scope);
    assert_ne!(checked_r2.root_id(), i1);

    // 1. settle_on with matching root + scope_r2 + CheckedRoot(I2) while I1 debt is live:
    //    MUST return None, MUST NOT adopt I2, MUST NOT prune debt or mutate scope/rescopes.
    let seen_same_root = Observation {
        root: orig_root.clone(),
        leaves: BTreeMap::new(),
        scope: scope_r2.clone(),
    };
    let res_on = world.ring.settle_on(
        &world.root,
        &seen_same_root,
        &BTreeMap::new(),
        Some(&checked_r2),
    );
    assert!(
        res_on.is_none(),
        "settle_on must refuse (None) when root_id mismatches and watch has pending debt"
    );
    assert_eq!(
        world.ring.state().root_id,
        i1,
        "settle_on must NOT adopt I2 after pruning I1 debt via take_scope"
    );
    assert!(
        world.ring.has_debt(),
        "settle_on must NOT prune watch.debt via take_scope before checking root_id adoption guard"
    );
    assert_eq!(
        world.ring.state().watch.scope(),
        Some(&orig_scope),
        "settle_on must NOT mutate watch.scope before checking root_id adoption guard"
    );
    assert_eq!(world.ring.state().watch.rescopes(), orig_rescopes);

    // 2. settle_on_moved with matching root + scope_r2 + CheckedRoot(I2) while I1 debt is live:
    let res_moved = world.ring.settle_on_moved(
        &world.root,
        &orig_root,
        &scope_r2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some(&checked_r2),
    );
    assert!(
        res_moved.is_none(),
        "settle_on_moved must refuse (None) when root_id mismatches and watch has pending debt"
    );
    assert_eq!(
        world.ring.state().root_id,
        i1,
        "settle_on_moved must NOT adopt I2 after pruning I1 debt via take_scope"
    );
    assert!(
        world.ring.has_debt(),
        "settle_on_moved must NOT prune watch.debt via take_scope before checking root_id adoption guard"
    );
    assert_eq!(world.ring.state().watch.scope(), Some(&orig_scope));
    assert_eq!(world.ring.state().watch.rescopes(), orig_rescopes);

    // 3. Non-empty holes (without debt): clear debt first, push an open R1 hole,
    //    then verify settle_on & settle_on_moved refuse without mutating scope/rescopes.
    {
        let retired = world.ring.state_to_push().watch.clear_all_debt();
        drop(retired);
    }
    assert!(!world.ring.has_debt());
    let hole_after = Root(format!("{}-open-hole", orig_root.0));
    let hole_obs = Observation {
        root: hole_after.clone(),
        leaves: BTreeMap::from([("a.md".to_owned(), [7u8; 32])]),
        scope: orig_scope.clone(),
    };
    let hole_step = world.ring.state().watch.step(&hole_obs).unwrap();
    {
        let mut st = world.ring.state_to_push();
        let RingState {
            ring, watch, holes, ..
        } = &mut *st;
        let (seq, retired) = wire_serve::watch::reserve(ring, watch, &hole_step);
        holes.push_back(Hole {
            seq,
            kept: Arc::new(BTreeMap::new()),
            step: Arc::new(hole_step),
            waits: 0,
            handed: fs::PreparedBaseline::default(),
        });
        drop(retired);
    }
    assert!(!world.ring.state().holes.is_empty());
    let seen_hole_root = Observation {
        root: hole_after.clone(),
        leaves: BTreeMap::new(),
        scope: scope_r2.clone(),
    };
    assert!(
        world
            .ring
            .settle_on(
                &world.root,
                &seen_hole_root,
                &BTreeMap::new(),
                Some(&checked_r2)
            )
            .is_none(),
        "settle_on must refuse (None) when root_id mismatches and open holes exist"
    );
    assert_eq!(
        world.ring.state().watch.scope(),
        Some(&orig_scope),
        "settle_on must NOT mutate watch.scope before refusing on non-empty holes"
    );
    assert_eq!(world.ring.state().watch.rescopes(), orig_rescopes);
    assert!(
        world
            .ring
            .settle_on_moved(
                &world.root,
                &hole_after,
                &scope_r2,
                &BTreeMap::new(),
                &BTreeMap::new(),
                Some(&checked_r2)
            )
            .is_none(),
        "settle_on_moved must refuse (None) when root_id mismatches and open holes exist"
    );
    assert_eq!(
        world.ring.state().watch.scope(),
        Some(&orig_scope),
        "settle_on_moved must NOT mutate watch.scope before refusing on non-empty holes"
    );
    assert_eq!(world.ring.state().watch.rescopes(), orig_rescopes);
}

/// PR #732 R1 P1 #3 (`ring.rs:4318-4332`):
/// `settle()` `None` arm must check `state.watch.stands_at(&head.0, &memo_scope)`
/// (not root-only `r.0 == head.0`), and must refuse `WouldBlock` when
/// `baseline == None` raced a concurrent prime onto a different root/scope.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr732_r1_p1_3_settle_none_arm_checks_stands_at_and_handles_unprimed_prime_race() {
    // Part A: `watch.root()` matches `head`, but `watch.scope()` moved off `memo_scope`
    // while `state.root_id == I1 != I2`. `settle()` `None` arm must NOT adopt `I2`.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        let (r1_root, _) = ring.prime(&ws_root, &registry).unwrap();
        let i1 = ring.state().root_id;

        // Build a different Scope value to move `watch.scope` off `memo_scope`.
        let tmp_scope_dir = dir.path().join("scope-other");
        std::fs::create_dir_all(tmp_scope_dir.join("meridian")).unwrap();
        std::fs::write(
            tmp_scope_dir.join(fs::domain::DOMAIN_CONFIG_PATH),
            "---\nignore:\n  - \"nonexistent.md\"\n---\n# Domain\n",
        )
        .unwrap();
        let (_, _, other_scope) =
            fs::domain_snapshot_scoped(&fs::WorkspaceRoot(tmp_scope_dir)).unwrap();

        // Replace R1 -> R2 with identical content so `head == r1_root` and `behind == None`.
        let moved = ws_root.0.with_file_name("ws-pr732-r1-p1-3a-old");
        std::fs::rename(&ws_root.0, &moved).unwrap();
        std::fs::create_dir_all(&ws_root.0).unwrap();
        std::fs::write(ws_root.0.join("a.md"), body("a.md", 0)).unwrap();
        let _ = registry.retire_if_published_root_invalid(&ws_root.0);
        let cache_r2 = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache_r2);

        let (announced, resume) = ring.pause_next_door_observation();
        let settle_res = std::thread::scope(|scope| {
            let reg_ref = &registry;
            let ws_ref = &ws_root;
            let ring_ref = &ring;
            let cache_ref = &cache_r2;
            let handle = scope.spawn(move || {
                let _r2_lock = fs::WriteLock::acquire(ws_ref).unwrap();
                let door_r2 = DoorPlane::published(reg_ref, ws_ref, ring_ref, cache_ref);
                door_r2.chain_head()
            });
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            let cache_guard = cache_r2.lock().unwrap();
            resume.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            // Change watch.scope while keeping watch.root == r1_root and root_id == I1.
            let retired = ring.state().watch.take_scope(&other_scope);
            drop(retired);
            assert_eq!(ring.watch_root(), Some(r1_root));
            assert_eq!(ring.state().root_id, i1);
            drop(cache_guard);
            handle.join().unwrap()
        });

        assert!(
            settle_res.is_err(),
            "settle() None arm must return Err(WouldBlock) when watch.scope != memo_scope \
             (!stands_at); got Ok({settle_res:?}), state.root_id={:?}",
            ring.state().root_id
        );
        assert_eq!(
            ring.state().root_id,
            i1,
            "settle() None arm must NOT stamp I2 when !watch.stands_at(&head.0, &memo_scope)"
        );
    }

    // Part B: `baseline == None` (ring unprimed at settle entry) races a concurrent
    // prime onto `I2` at a different root before `settle()` finishes.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);
        let i2 = crate::feed::dir_identity(&ws_root.0).ok();

        let (announced, resume) = ring.pause_next_door_observation();
        let settle_res = std::thread::scope(|scope| {
            let reg_ref = &registry;
            let ws_ref = &ws_root;
            let ring_ref = &ring;
            let cache_ref = &cache;
            let handle = scope.spawn(move || {
                let _lock = fs::WriteLock::acquire(ws_ref).unwrap();
                let door = DoorPlane::published(reg_ref, ws_ref, ring_ref, cache_ref);
                door.chain_head()
            });
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            let cache_guard = cache.lock().unwrap();
            resume.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            // Ring was unprimed when settle() read `baseline == None`. Now prime it
            // onto I2 at a DIFFERENT root while settle() waits on `cache`.
            let other_obs = Observation {
                root: Root("different-primed-root".to_owned()),
                leaves: BTreeMap::new(),
                scope: fs::domain::Scope::builtin(),
            };
            let snap = PrimeSnapshot::held(fs::PreparedBaseline::default(), None);
            {
                let mut st = ring.state();
                assert!(
                    wire_serve::watch::prime(&ws_root, &mut st.watch, snap, &other_obs).unwrap()
                );
                st.root_id = i2;
            }
            drop(cache_guard);
            handle.join().unwrap()
        });

        assert!(
            settle_res.is_err(),
            "settle() None arm must return Err(WouldBlock) when baseline==None raced a \
             concurrent I2 prime onto a different root/scope; got Ok({settle_res:?})"
        );
    }
}

/// PR #733 R1 P1 (`ring.rs:888-905`):
/// `acquire_handover_write_lock` must map `WriteLock::acquire_within`'s
/// `ErrorKind::NotFound` (missing/mid-swap workspace root) to
/// `ErrorCode::WorkspaceBusy` and collapse/retire the live feed, so
/// `prepare_unvouchable_unquiesced` / `flush_subscribed_rings` refuse handover
/// instead of swallowing `IoError` into `skipped_io` and committing unflushed.
#[cfg(unix)]
#[test]
fn pr733_r1_p1_handover_write_lock_notfound_returns_busy_and_collapses_feed() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    let theirs = world.root.0.join(THEIRS);
    std::fs::write(&theirs, "").unwrap();
    for _ in 0..=LATE_WAITS {
        world.ring.drain(&world.root, None, false);
    }
    assert!(
        world.ring.has_debt(),
        "precondition: pending debt requires abandon under flock"
    );

    let (_, live_feed) = world.registry.published_memo(&world.root.0).unwrap();
    let live_feed = live_feed.expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    live_feed.set_drop_root_self(true);

    // Move workspace away (swap gap: path absent on disk).
    let moved = world.root.0.with_file_name("ws-pr733-r1-p1-old");
    std::fs::rename(&world.root.0, &moved).unwrap();
    assert!(!world.root.0.exists());

    let err = world
        .ring
        .prepare_unvouchable_unquiesced(&world.root, &world.registry)
        .expect_err("prepare_unvouchable_unquiesced must fail when workspace is absent");
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "acquire_handover_write_lock NotFound must map to WorkspaceBusy (not IoError that \
         prepare_subscribed_rings_unquiesced swallows into skipped_io); got {err:?}"
    );
    assert!(
        live_feed.root_lost(),
        "acquire_handover_write_lock NotFound must collapse the live feed"
    );
}

/// PR #742 R1 P1 #1 (`ring.rs:4000-4001` under `write_lock` at `:3576`):
/// On an ordinary mover race during `WorkspaceRing::prime()`, the fallback
/// MUST drop `.meridian/write.lock` before re-capturing a `PrimeSnapshot`
/// off-lock (never running a full-corpus walk while holding `write.lock`).
#[test]
fn pr742_r1_p1_1_prime_mover_race_does_not_hold_write_lock_for_corpus_walk() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);

    let (snap1_announced, snap1_resume) = ring.pause_next_prime_snapshot();
    let (memo_announce, memo_announced) = std::sync::mpsc::channel();
    let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
    *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

    let (prime_res, fallback_off_lock) = std::thread::scope(|scope| {
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

        // Attempt 0 snapshot has a.md = v0; move disk+memo to v1.
        snap1_announced
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        std::fs::write(ws_ref.0.join("a.md"), body("a.md", 1)).unwrap();
        let cache = reg_ref.domain_cache(&ws_ref.0);
        let _ = observe(reg_ref, ws_ref, &cache);
        snap1_resume.send(()).unwrap();

        // Inside cycle_locked(Work::Prime), seen has v1; edit disk to v2 so
        // wire_serve::watch::prime's read_verified returns Ok(false).
        memo_announced
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        std::fs::write(ws_ref.0.join("a.md"), body("a.md", 2)).unwrap();
        // Arm a second pause_next_prime_snapshot: if the fallback drops
        // write.lock and retries off-lock, snap2_announced MUST fire AND
        // fs::WriteLock::acquire(&ws_root) MUST succeed while parked there.
        let (snap2_announced, snap2_resume) = ring_ref.pause_next_prime_snapshot();
        memo_resume.send(()).unwrap();

        let off_lock = match snap2_announced.recv_timeout(Duration::from_secs(3)) {
            Ok(()) => {
                let lock_free = fs::WriteLock::acquire(ws_ref).is_ok();
                snap2_resume.send(()).unwrap();
                lock_free
            }
            Err(_) => false,
        };
        (handle.join().unwrap(), off_lock)
    });

    assert!(
        fallback_off_lock,
        "Work::Prime mover-race fallback must drop .meridian/write.lock and re-capture \
         PrimeSnapshot off-lock (never walk the full corpus under write.lock)"
    );
    let (primed_root, _) = prime_res.expect("prime() must succeed on off-lock retry");
    assert_eq!(ring.watch_root(), Some(primed_root));
}

/// PR #742 R1 P1 #2 (`ring.rs:3576,:3995-4015`):
/// A root swap `R1 -> R2` landing after `pause_after_memo_observation` during
/// `Work::Prime` must return `Locked::StalePair` so `cycle_unless` retries on
/// `R2` (never returning `Locked::Done` with an unprimed watch), and a swap gap
/// (`NotFound`) must return retryable `WorkspaceBusy` (never hard `IoError`).
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr742_r1_p1_2_prime_mover_race_retries_on_root_swap_and_swap_gap() {
    // Part A: R1 -> R2 lands right before wire_serve::watch::prime runs read_verified.
    // cycle_locked must return StalePair so cycle_unless retries on R2 and primes I2.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let (prime_res, i2) = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            std::fs::write(ws_ref.0.join("a.md"), body("a.md", 1)).unwrap();
            let cache = reg_ref.domain_cache(&ws_ref.0);
            let _ = observe(reg_ref, ws_ref, &cache);
            snap_resume.send(()).unwrap();

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            let moved = ws_ref.0.with_file_name("ws-pr742-r1-p1-2a-old");
            std::fs::rename(&ws_ref.0, &moved).unwrap();
            std::fs::create_dir_all(&ws_ref.0).unwrap();
            std::fs::write(ws_ref.0.join("a.md"), body("a.md", 2)).unwrap();
            let i2 = crate::feed::dir_identity(&ws_ref.0).ok();
            memo_resume.send(()).unwrap();

            (handle.join().unwrap(), i2)
        });

        let (primed_root, _) = prime_res.expect(
            "prime() must retry via Locked::StalePair when R1->R2 lands during Work::Prime",
        );
        assert_eq!(ring.watch_root(), Some(primed_root));
        assert_eq!(ring.state().root_id, i2);
    }

    // Part B: workspace enters rename swap gap (absent on disk) right before
    // wire_serve::watch::prime runs read_verified -> must return WorkspaceBusy,
    // never hard IoError.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let prime_res = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            std::fs::write(ws_ref.0.join("a.md"), body("a.md", 1)).unwrap();
            let cache = reg_ref.domain_cache(&ws_ref.0);
            let _ = observe(reg_ref, ws_ref, &cache);
            snap_resume.send(()).unwrap();

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            let moved = ws_ref.0.with_file_name("ws-pr742-r1-p1-2b-old");
            std::fs::rename(&ws_ref.0, &moved).unwrap();
            memo_resume.send(()).unwrap();

            handle.join().unwrap()
        });

        let err = prime_res.expect_err("prime() during swap gap must fail");
        assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "prime() hitting swap gap must return retryable WorkspaceBusy, never IoError; got {err:?}"
        );
    }
}

/// PR #742 R1 older sibling P1 (`ring.rs:920-933`):
/// `map_prep_obs_err` must map `ErrorKind::NotFound` (root swap gap) to
/// `ErrorCode::WorkspaceBusy` and collapse/retire the live feed so
/// `prepare_subscribed_rings_unquiesced` / `flush_subscribed_rings` refuse
/// handover rather than swallowing `IoError` and committing unflushed.
#[cfg(unix)]
#[test]
fn pr742_r1_older_p1_map_prep_obs_err_notfound_returns_busy() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    ring.prime(&ws_root, &registry).unwrap();

    let (cache, live_feed) = registry.published_memo(&ws_root.0).unwrap();
    let live_feed = live_feed.expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    live_feed.set_drop_root_self(true);

    // Park flush_detect_prewalked inside existing_patched_cache_within on `cache`,
    // then move `ws` away (swap gap) so apply_pending_and_lock returns NotFound
    // into `map_prep_obs_err`.
    let res = std::thread::scope(|scope| {
        let cache_guard = cache.lock().unwrap();
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || {
            ring_ref.flush_detect_prewalked(ws_ref, reg_ref, Duration::from_secs(2))
        });
        std::thread::sleep(Duration::from_millis(80));
        let moved = ws_ref.0.with_file_name("ws-pr742-r1-older-p1-old");
        std::fs::rename(&ws_ref.0, &moved).unwrap();
        drop(cache_guard);
        handle.join().unwrap()
    });

    let err = res.expect_err("flush_detect_prewalked during swap gap must fail");
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "map_prep_obs_err must map NotFound to WorkspaceBusy (not IoError that handover swallows); \
         got {err:?}"
    );
    assert!(
        live_feed.root_lost(),
        "map_prep_obs_err on NotFound must collapse the live feed"
    );

    // Direct check of map_prep_obs_err(NotFound) itself (maps NotFound -> WorkspaceBusy).
    let direct = WorkspaceRing::map_prep_obs_err(
        &ws_root,
        &registry,
        &std::io::Error::from(std::io::ErrorKind::NotFound),
        None,
        live_root_id(&ws_root.0),
    );
    assert_eq!(
        direct.code,
        ErrorCode::WorkspaceBusy,
        "map_prep_obs_err(NotFound) must map to WorkspaceBusy; got {direct:?}"
    );
}

/// Ignored benchmark for PR #742 R1 P1 #1 (`f504c076` 350k-tree flock-hold ask):
/// Measures `.meridian/write.lock` hold duration during a 1-file mover race in
/// `WorkspaceRing::prime()` on the tree named by `MRD_BENCH_350K_DIR`.
#[test]
#[ignore = "350k-tree flock-hold measurement; run with MRD_BENCH_350K_DIR=<path>"]
fn bench_prime_mover_race_flock_hold_350k() {
    let ws_path = std::path::PathBuf::from(
        std::env::var("MRD_BENCH_350K_DIR").expect("MRD_BENCH_350K_DIR must be set"),
    );
    let cache_dir = tempfile::tempdir().unwrap();
    let mut config = crate::Config::for_cache_root(cache_dir.path().join("cache"));
    config.socket_path = cache_dir.path().join("daemon.sock");
    config.state_path = cache_dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws_path).unwrap());
    let target_file = ws_root.0.join("d000/f0000.md");
    std::fs::write(&target_file, "# v0\n").unwrap();

    // Pre-warm the published memo so we isolate the Work::Prime mover-race flock hold.
    let cache = registry.domain_cache(&ws_root.0);
    let t_warm = Instant::now();
    let _ = observe(&registry, &ws_root, &cache);
    eprintln!(
        "BENCH_WARM_MS={:.1}",
        t_warm.elapsed().as_secs_f64() * 1000.0
    );

    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
    let (memo_announce, memo_announced) = std::sync::mpsc::channel();
    let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
    *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

    let (prime_res, writer_wait_ms, phases) = std::thread::scope(|scope| {
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || {
            let ledger = timing::op::begin();
            let res = ring_ref.prime(ws_ref, reg_ref);
            (res, ledger.render())
        });

        snap_announced
            .recv_timeout(Duration::from_secs(300))
            .unwrap();
        std::fs::write(&target_file, "# v1\n").unwrap();
        let _ = observe(reg_ref, ws_ref, &cache);
        snap_resume.send(()).unwrap();

        memo_announced
            .recv_timeout(Duration::from_secs(300))
            .unwrap();
        std::fs::write(&target_file, "# v2\n").unwrap();
        let t_lock_wait = Instant::now();
        memo_resume.send(()).unwrap();
        // Measure how long a concurrent writer blocks on .meridian/write.lock
        // after wire_serve::watch::prime hits the 1-file mover race.
        let lock = fs::WriteLock::acquire_within(ws_ref, Duration::from_secs(600))
            .expect("concurrent writer acquires write.lock");
        let wait_ms = t_lock_wait.elapsed().as_secs_f64() * 1000.0;
        drop(lock);

        let (res, phases) = handle.join().unwrap();
        (res, wait_ms, phases)
    });

    eprintln!("BENCH_PRIME_OK={}", prime_res.is_ok());
    eprintln!("BENCH_WRITER_FLOCK_WAIT_MS={writer_wait_ms:.2}");
    eprintln!("BENCH_PHASES={phases}");
    prime_res.expect("prime() must succeed");
}

// ---------------------------------------------------------------------------
// PR #742 R2 follow-up: Prime Error Rule Table + ba898a35's 3 tightenings
// ---------------------------------------------------------------------------

/// PR #742 R2 P1 (`ring.rs:2886-2895`) + tightening #2:
/// When an atomic `R1 -> R2` root swap completes mid-`PrimeSnapshot::take*`
/// (so `ws_root.0.exists() == true` when `PrimeSnapshot` returns `Err`),
/// `prime()` MUST NOT return hard `IoError` — it must evaluate
/// `retire_if_published_root_invalid` unconditionally (collapsing `R1`'s stale
/// published memo/feed) and retry on `R2` within the shared `prime_deadline`.
#[cfg(unix)]
#[test]
fn pr742_r2_p1_prime_snapshot_atomic_swap_retries_on_r2_and_retires_r1() {
    use model::bytes::{ByteIdentity, ByteLease, ByteRetention, RetainedBytes, SharedBytes};
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct SimpleVersion(SharedBytes);
    impl RetainedBytes for SimpleVersion {
        fn identity(&self) -> ByteIdentity {
            ByteIdentity {
                digest: model::leaf_digest(self.0.as_bytes()),
                len: self.0.len() as u64,
            }
        }
        fn pin(&self) -> std::io::Result<Box<dyn ByteLease>> {
            Ok(Box::new(self.0.clone()))
        }
    }

    #[derive(Debug)]
    struct SwapOnFirstRetain {
        ws_root: std::path::PathBuf,
        staging_r2: std::path::PathBuf,
        old_r1: std::path::PathBuf,
        calls: AtomicUsize,
    }
    impl ByteRetention for SwapOnFirstRetain {
        fn retain(&self, bytes: Vec<u8>) -> std::io::Result<Arc<dyn RetainedBytes>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Complete atomic R1 -> R2 swap so ws_root.exists() is TRUE when Err returns.
                std::fs::rename(&self.ws_root, &self.old_r1).unwrap();
                std::fs::rename(&self.staging_r2, &self.ws_root).unwrap();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "simulated mid-walk vanish during completed R1->R2 swap",
                ));
            }
            Ok(Arc::new(SimpleVersion(SharedBytes::from(bytes))))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let staging_r2 = dir.path().join("ws-r2-staging");
    let old_r1 = dir.path().join("ws-r1-old");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    std::fs::create_dir_all(&staging_r2).unwrap();
    std::fs::write(staging_r2.join("b.md"), body("b.md", 1)).unwrap();

    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let id_r1 = crate::feed::dir_identity(&ws_root.0).unwrap();
    let id_r2 = crate::feed::dir_identity(&staging_r2).unwrap();
    assert_ne!(id_r1, id_r2);

    // Pre-publish R1's memo + live feed so we can assert tightening #2 (unconditional retire).
    let cache_r1 = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache_r1);
    let (_, live_feed_r1) = registry.published_memo(&ws_root.0).unwrap();
    let live_feed_r1 = live_feed_r1.expect("R1 live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    live_feed_r1.set_drop_root_self(true);

    let retention = Arc::new(SwapOnFirstRetain {
        ws_root: ws_root.0.clone(),
        staging_r2,
        old_r1,
        calls: AtomicUsize::new(0),
    });
    let ring = Arc::new(WorkspaceRing::with_retention(
        &ws_root,
        retention.clone() as Arc<dyn ByteRetention>,
    ));
    let _sub = ring.subscribe();

    let res = ring.prime(&ws_root, &registry);
    assert!(
        res.is_ok(),
        "prime() after completed atomic R1->R2 swap during PrimeSnapshot must retry onto R2 \
         (never hard IoError); got {res:?}"
    );
    assert!(
        live_feed_r1.root_lost(),
        "tightening #2: R1 live feed must be retired/collapsed unconditionally (not short-circuited)"
    );
    assert_eq!(
        ring.state().root_id,
        Some(id_r2),
        "ring must be primed on R2 root identity"
    );
}

/// PR #742 R2 older P1 (`ring.rs:3557-3571`, `:2696`, `:2747`):
/// Attempt-0 `domain_cache_for_ring` `NotFound` and `cycle_locked(Work::Prime)`
/// `WriteLock::acquire_within` `NotFound` must map to `WorkspaceBusy` (retiring
/// any stale published memo/feed), never hard `IoError`.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr742_r2_older_p1_prime_attempt0_notfound_and_flock_notfound_return_busy() {
    // Sub-case A1 (PR #634 R4 P1 #3 preservation): pre-existing deleted workspace
    // (already absent before `prime()` begins) preserves `IoError` (NotFound).
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-missing");
        std::fs::create_dir_all(&ws).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        std::fs::remove_dir_all(&ws_root.0).unwrap();

        let err = ring
            .prime(&ws_root, &registry)
            .expect_err("prime() on already-deleted root must fail");
        assert_eq!(
            err.code,
            ErrorCode::IoError,
            "already-deleted root before prime() begins must preserve IoError (PR #634 R4 P1 #3); \
             got {err:?}"
        );
    }

    // Sub-case A2: mid-prime swap gap during attempt-0 `domain_cache_for_ring`
    // (root existed when `prime()` started, then disappeared mid-observation)
    // -> retires stale live feed and returns `WorkspaceBusy` (never `IoError`).
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-mid-domain-cache-gap");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);
        let (_, live_feed) = registry.published_memo(&ws_root.0).unwrap();
        let live_feed = live_feed.expect("live feed");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        live_feed.set_drop_root_self(true);

        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        let (apply_tx, apply_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() = Some((ws_root.0.clone(), apply_tx, rel_rx));
        live_feed.note_dirty([Path::new("a.md")]);

        let err = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            apply_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt-0 domain_cache_for_ring parked in apply");
            let moved = ws_ref.0.with_file_name("ws-mid-domain-cache-gap-old");
            std::fs::rename(&ws_ref.0, &moved).unwrap();
            rel_tx.send(()).unwrap();
            handle.join().unwrap()
        })
        .expect_err("mid-prime swap gap during attempt-0 domain_cache_for_ring must fail");

        assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "mid-prime swap gap during attempt-0 domain_cache_for_ring must return WorkspaceBusy, \
             not IoError; got {err:?}"
        );
        assert!(
            live_feed.root_lost(),
            "mid-prime swap gap during attempt-0 domain_cache_for_ring must collapse stale live feed"
        );
    }

    // Sub-case B: cycle_locked(Work::Prime) WriteLock::acquire_within NotFound during swap gap
    // -> retires stale live feed and returns WorkspaceBusy (never IoError).
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-flock-gap");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);
        let (_, live_feed) = registry.published_memo(&ws_root.0).unwrap();
        let live_feed = live_feed.expect("live feed");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        live_feed.set_drop_root_self(true);

        let ring = registry.ring(&ws_root.0);
        let _sub = registry.subscribe(&ws_root.0);
        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();

        let err = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            let moved = ws_ref.0.with_file_name("ws-flock-gap-old");
            std::fs::rename(&ws_ref.0, &moved).unwrap();
            snap_resume.send(()).unwrap();
            handle.join().unwrap()
        })
        .expect_err("prime() hitting swap gap before WriteLock::acquire_within must fail");

        assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "cycle_locked(Work::Prime) WriteLock::acquire_within NotFound must return \
             WorkspaceBusy, never IoError; got {err:?}"
        );
        assert!(
            live_feed.root_lost(),
            "cycle_locked(Work::Prime) WriteLock NotFound must retire/collapse stale live feed"
        );
    }
}

/// PR #742 R2 P2 #1 (`ring.rs:2746-2748`, `:2859-2870`):
/// Transient `WouldBlock`/`TimedOut`/`ConnectionAborted` from `door_observation`
/// during `was_unprimed` priming must map to `WorkspaceBusy` (never `IoError`),
/// a completed `R1 -> R2` swap retries within shared `prime_deadline` while
/// retiring stale state, a swap gap returns `WorkspaceBusy`, and a persistent
/// I/O error on an intact root preserves `IoError`.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr742_r2_p2_1_prime_door_observation_transient_busy_returns_workspace_busy() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws-obs-busy");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let cache = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache);
    let (_, live_feed) = registry.published_memo(&ws_root.0).unwrap();
    let live_feed = live_feed.expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    live_feed.set_drop_root_self(true);

    let ring = registry.ring(&ws_root.0);
    let _sub = registry.subscribe(&ws_root.0);
    let attempt_checked = registry
        .require_published_cache_root(&ws_root.0, &cache)
        .expect("R1 cache checked root");
    let budget_left = Duration::from_secs(5);

    // 1. Transient WouldBlock / TimedOut / ConnectionAborted on intact root -> WorkspaceBusy (no retry).
    for kind in [
        std::io::ErrorKind::WouldBlock,
        std::io::ErrorKind::TimedOut,
        std::io::ErrorKind::ConnectionAborted,
    ] {
        let io_err = std::io::Error::from(kind);
        match ring.classify_prime_door_obs_err(
            &ws_root,
            &registry,
            &cache,
            &attempt_checked,
            &io_err,
            0,
            3,
            budget_left,
        ) {
            PrimeObsErrOutcome::Fail(err) => assert_eq!(
                err.code,
                ErrorCode::WorkspaceBusy,
                "door_observation {kind:?} must map to WorkspaceBusy, not IoError; got {err:?}"
            ),
            PrimeObsErrOutcome::Retry => {
                panic!(
                    "door_observation {kind:?} on intact root must return WorkspaceBusy, not retry"
                )
            }
        }
    }

    // 2. Genuine environmental IoError on intact root -> IoError (no retry).
    let perm_err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    match ring.classify_prime_door_obs_err(
        &ws_root,
        &registry,
        &cache,
        &attempt_checked,
        &perm_err,
        0,
        3,
        budget_left,
    ) {
        PrimeObsErrOutcome::Fail(err) => assert_eq!(
            err.code,
            ErrorCode::IoError,
            "door_observation PermissionDenied on intact root must preserve IoError; got {err:?}"
        ),
        PrimeObsErrOutcome::Retry => {
            panic!("intact-root PermissionDenied must not retry")
        }
    }

    // 3. Completed R1 -> R2 swap during door_observation -> retires stale R1 feed & retries on R2.
    let moved = ws_root.0.with_file_name("ws-obs-busy-old");
    std::fs::rename(&ws_root.0, &moved).unwrap();
    std::fs::create_dir_all(&ws_root.0).unwrap();
    std::fs::write(ws_root.0.join("b.md"), body("b.md", 1)).unwrap();
    let swap_err = std::io::Error::from(std::io::ErrorKind::WouldBlock);
    assert!(
        matches!(
            ring.classify_prime_door_obs_err(
                &ws_root,
                &registry,
                &cache,
                &attempt_checked,
                &swap_err,
                0,
                3,
                budget_left,
            ),
            PrimeObsErrOutcome::Retry
        ),
        "completed R1->R2 swap with budget remaining must retry on R2"
    );
    assert!(
        live_feed.root_lost(),
        "completed R1->R2 swap during door_observation must retire stale R1 live feed"
    );

    // 3b (PR #751 R1 P1 #3): even AFTER Cache(R1) was already retired (so
    // retire_if_published_root_invalid returns false) and door_observation
    // returned WouldBlock, pinned attempt_checked + !is_published_prime_pair
    // still classifies it as Retry on R2 (never WorkspaceBusy).
    assert!(
        !registry.retire_if_published_root_invalid(&ws_root.0),
        "precondition: R1 cache already retired"
    );
    assert!(
        matches!(
            ring.classify_prime_door_obs_err(
                &ws_root,
                &registry,
                &cache,
                &attempt_checked,
                &swap_err,
                0,
                3,
                budget_left,
            ),
            PrimeObsErrOutcome::Retry
        ),
        "PR #751 R1 P1 #3: already-retired Cache(R1) on completed R1->R2 swap must still retry on R2"
    );

    // 4. Exhausted shared wait budget on completed swap -> WorkspaceBusy (no retry).
    match ring.classify_prime_door_obs_err(
        &ws_root,
        &registry,
        &cache,
        &attempt_checked,
        &swap_err,
        0,
        3,
        Duration::ZERO,
    ) {
        PrimeObsErrOutcome::Fail(err) => assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "exhausted shared wait budget on swap must return WorkspaceBusy; got {err:?}"
        ),
        PrimeObsErrOutcome::Retry => panic!("exhausted shared wait budget must not retry"),
    }
}

/// PR #742 R2 P2 #3 + PR #751 R1 P1 #1 + tightening #1:
/// (A) Off-lock O(corpus) `PrimeSnapshot` time exceeding `prime_budget` does NOT
/// starve `WriteLock::acquire_within` or suppress Attempt-1 `PrimeRaced` retry;
/// (B) Cumulative `WriteLock` wait across Attempt 0 + Attempt 1 is bounded by
/// `prime_budget` (no budget multiplication);
/// (C) Zero `prime_budget` on Attempt 0 stays non-failing when uncontended.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr742_r2_p2_3_shared_prime_deadline_and_attempt0_zero_budget_uncontended() {
    // Sub-case A (PR #751 R1 P1 #1): off-lock snapshot takes > prime_budget (120ms > 80ms)
    // and hits PrimeRaced -> wait_remaining is still ~80ms, so Attempt 1 RETRIES and SUCCEEDS!
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-large-snap");
        std::fs::create_dir_all(&ws).unwrap();
        let a = ws.join("a.md");
        std::fs::write(&a, body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(80);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let res = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            // Simulate slow off-lock O(corpus) snapshot exceeding prime_budget (120ms > 80ms).
            std::thread::sleep(Duration::from_millis(120));
            std::fs::write(&a, body("a.md", 1)).unwrap();
            let _ = observe(reg_ref, ws_ref, &cache);
            snap_resume.send(()).unwrap();

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            std::fs::write(&a, body("a.md", 2)).unwrap();
            memo_resume.send(()).unwrap();

            handle.join().unwrap()
        });

        res.expect(
            "PR #751 R1 P1 #1: slow off-lock PrimeSnapshot exceeding prime_budget must not \
             starve flock wait or suppress Attempt-1 PrimeRaced retry",
        );
    }

    // Sub-case B: cumulative WriteLock wait budget is shared across Attempt 0 -> Attempt 1
    // (attempt 0 waits ~100ms of a 140ms budget, then hits PrimeRaced -> attempt 1 gets
    // only ~40ms, NOT a fresh 140ms, so a 200ms flock hold fails well below 2*prime_budget).
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-cum-budget");
        std::fs::create_dir_all(&ws).unwrap();
        let a = ws.join("a.md");
        std::fs::write(&a, body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(140);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let (res, attempt1_wait) = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            std::fs::write(&a, body("a.md", 1)).unwrap();
            let _ = observe(reg_ref, ws_ref, &cache);
            // Hold write.lock for 100ms across attempt 0's acquire_within (~40ms left).
            let lock0 = fs::WriteLock::acquire(ws_ref).unwrap();
            snap_resume.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(lock0);

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            std::fs::write(&a, body("a.md", 2)).unwrap();
            // Arm pause before attempt 1 reaches WriteLock::acquire_within so
            // we deterministically hold write.lock across attempt 1's wait.
            let (retry_announced, retry_resume) = ring_ref.pause_next_prime_snapshot();
            memo_resume.send(()).unwrap();
            retry_announced
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            let lock1 = fs::WriteLock::acquire(ws_ref).unwrap();
            let t1 = Instant::now();
            retry_resume.send(()).unwrap();
            let res = handle.join().unwrap();
            let elapsed1 = t1.elapsed();
            drop(lock1);
            (res, elapsed1)
        });

        let err = res.expect_err("attempt 1 under contended write.lock must time out");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            attempt1_wait < Duration::from_millis(120),
            "attempt 1 must share remaining wait budget (~40ms), not a fresh 140ms budget \
             (attempt1_wait={attempt1_wait:?})"
        );
    }

    // Sub-case C (tightening #1): zero prime_budget on attempt 0 still succeeds when uncontended.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-zero-budget");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::ZERO;
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        ring.prime(&ws_root, &registry).expect(
            "tightening #1: attempt 0 with zero prime_budget must succeed when uncontended",
        );
    }
}

/// PR #742 R2 P2 #2 + PR #751 R1 P1 #2 + tightening #3 (`ring.rs:888-955`):
/// (A) When a handover caller holds `CheckedRoot(R1)` and `R1 -> R2` + concurrent
/// `Cache(R2)` re-publication happens (so `retire_if_published_root_invalid` is
/// `false`), a non-`NotFound` `WriteLock` error maps to `WorkspaceBusy`;
/// (B) In `try_abandon_replaced_root_under_flock` (locking a STABLE `R2` while
/// `state.root_id` is still `R1`), a persistent `.meridian` fault on `R2` maps
/// to `IoError` (`skipped_io`), NEVER wedging daemon succession in `WorkspaceBusy`;
/// (C) `map_prep_obs_err` retires stale published state even on `WouldBlock` and
/// compares `pre_root_id` / `CheckedRoot` against concurrent `R2` re-publication.
#[cfg(unix)]
#[test]
fn pr742_r2_p2_2_handover_write_lock_concurrent_r2_republication_returns_busy() {
    let mut world = World::new(false);
    let _ = numbered_review(&mut world);
    assert!(world.ring.has_untold(), "precondition: R1 open hole exists");
    let (cache_r1, _) = world.registry.published_memo(&world.root.0).unwrap();
    let checked_r1 = world
        .registry
        .require_published_cache_root(&world.root.0, &cache_r1)
        .expect("R1 checked root");

    // Replace R1 with R2 where `.meridian` is a regular file (so WriteLock::acquire_within
    // fails with AlreadyExists — NOT NotFound and NOT WouldBlock), AND warm Cache(R2) so
    // `registry.retire_if_published_root_invalid(&ws_root.0)` returns FALSE!
    let moved = world.root.0.with_file_name("ws-r2-repub-old");
    std::fs::rename(&world.root.0, &moved).unwrap();
    std::fs::create_dir_all(&world.root.0).unwrap();
    std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
    assert!(
        world
            .registry
            .retire_if_published_root_invalid(&world.root.0)
    );
    let cache_r2 = world.registry.domain_cache(&world.root.0);
    let _ = observe(&world.registry, &world.root, &cache_r2);
    // Replace `.meridian` with a regular file after observing R2.
    let dot_m = world.root.0.join(".meridian");
    if dot_m.exists() {
        std::fs::remove_dir_all(&dot_m).unwrap();
    }
    std::fs::write(&dot_m, "not a directory").unwrap();
    assert!(
        !world
            .registry
            .retire_if_published_root_invalid(&world.root.0),
        "precondition: Cache(R2) is published and valid for R2, so retire_if_published_root_invalid is false"
    );

    // (A) Handover caller holding CheckedRoot(R1): concurrent R2 re-publication -> WorkspaceBusy.
    let checked_err = WorkspaceRing::acquire_handover_write_lock(
        &world.root,
        &world.registry,
        Duration::from_millis(50),
        "flock.hold.handover",
        "test checked root",
        HandoverRootExpectation::Checked(&checked_r1),
    )
    .expect_err("acquire_handover_write_lock must fail when R2 .meridian is a file");
    assert_eq!(
        checked_err.code,
        ErrorCode::WorkspaceBusy,
        "tightening #3: handover WriteLock with CheckedRoot(R1) after R1->R2 + concurrent R2 \
         re-publication must return WorkspaceBusy (not IoError); got {checked_err:?}"
    );

    // (B) PR #751 R1 P1 #2: try_abandon_replaced_root_under_flock locks STABLE R2 (not stale R1),
    // so a persistent `.meridian` fault on stable R2 must surface IoError (not wedge in WorkspaceBusy).
    let abandon_err = world
        .ring
        .try_abandon_replaced_root_under_flock(&world.root, &world.registry)
        .expect_err("try_abandon_replaced_root_under_flock must fail when R2 .meridian is a file");
    assert_eq!(
        abandon_err.code,
        ErrorCode::IoError,
        "PR #751 R1 P1 #2: persistent .meridian fault on stable R2 in \
         try_abandon_replaced_root_under_flock must return IoError (skipped_io), never wedge \
         daemon succession in WorkspaceBusy; got {abandon_err:?}"
    );

    // (C) Direct check of map_prep_obs_err under concurrent R2 re-publication.
    let r1_id = crate::feed::dir_identity(&moved).ok();
    let r2_id = crate::feed::dir_identity(&world.root.0).ok();
    assert_ne!(r1_id, r2_id);
    let perm_err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let busy = WorkspaceRing::map_prep_obs_err(
        &world.root,
        &world.registry,
        &perm_err,
        Some(&checked_r1),
        r2_id,
    );
    assert_eq!(
        busy.code,
        ErrorCode::WorkspaceBusy,
        "tightening #3: map_prep_obs_err with stale CheckedRoot(R1) after concurrent R2 \
         re-publication must return WorkspaceBusy; got {busy:?}"
    );
    let busy_pre =
        WorkspaceRing::map_prep_obs_err(&world.root, &world.registry, &perm_err, None, r1_id);
    assert_eq!(
        busy_pre.code,
        ErrorCode::WorkspaceBusy,
        "tightening #3: map_prep_obs_err with stale pre_root_id after concurrent R2 \
         re-publication must return WorkspaceBusy; got {busy_pre:?}"
    );
    let intact =
        WorkspaceRing::map_prep_obs_err(&world.root, &world.registry, &perm_err, None, r2_id);
    assert_eq!(
        intact.code,
        ErrorCode::IoError,
        "map_prep_obs_err on intact root must preserve genuine IoError; got {intact:?}"
    );
}

/// PR #751 R2 P1 (`ring.rs:2843-2867`) + advisory P2 (`ring.rs:3735`):
/// (1) `cycle_prime` debits `door_observation`'s sequential queueing waits from
/// `wait_remaining`, so queueing inside `door_observation` leaves only the
/// remaining budget for `WriteLock::acquire_within`;
/// (2) when `door_observation`'s queueing wait exhausts `wait_remaining`, an
/// Attempt-0 `PrimeRaced` does NOT launch Attempt 1 (returns `WorkspaceBusy`);
/// (3) an off-lock O(corpus) `door_floor_sweep` walk exceeding `prime_budget`
/// is NOT debited from `wait_remaining`, so Attempt-1 `PrimeRaced` retry still
/// runs and succeeds;
/// (4) advisory P2: `Work::Prime` `WriteLock::acquire_within` `WouldBlock`
/// calls `retire_if_published_root_invalid` before returning `WorkspaceBusy`.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn pr751_r2_p1_prime_debits_door_observation_queueing_waits_and_p2_wouldblock_retire() {
    // Sub-case 1: attempt 0 queues ~100ms inside `door_observation`'s
    // `apply_pending_and_lock_timed` (`Mutex<DomainCache>` commit lock) out of
    // a 140ms `prime_budget`, then hits a held `.meridian/write.lock` ->
    // `WriteLock::acquire_within` must wait only the remaining ~40ms (< 100ms),
    // NOT a fresh 140ms.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-obs-debit-lock");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);
        let (_, live_feed) = registry.published_memo(&ws_root.0).unwrap();
        let live_feed = live_feed.expect("live feed");

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(140);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        // Park once in `domain_cache_for_ring`'s `apply_pending_and_lock_checked`,
        // then re-arm + mark dirty so the second park lands strictly inside
        // `door_observation_with_wait`'s `apply_paths_unlocked_inner` right
        // before its commit `lock_within_timed`.
        let (apply1_tx, apply1_rx) = std::sync::mpsc::channel();
        let (rel1_tx, rel1_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() =
            Some((ws_root.0.clone(), apply1_tx, rel1_rx));
        live_feed.note_dirty([Path::new("a.md")]);

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (res, flock_wait) = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            apply1_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("domain_cache_for_ring parked in apply_paths_unlocked_inner");
            let (apply2_tx, apply2_rx) = std::sync::mpsc::channel();
            let (rel2_tx, rel2_rx) = std::sync::mpsc::channel();
            *reg_ref.pause_in_feed_apply.lock().unwrap() =
                Some((ws_ref.0.clone(), apply2_tx, rel2_rx));
            live_feed.note_dirty([Path::new("a.md")]);
            rel1_tx.send(()).unwrap();

            apply2_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("door_observation parked in apply_paths_unlocked_inner");
            let memo_guard = cache.lock().unwrap();
            rel2_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(memo_guard);

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after PrimeSnapshot");
            let flock = fs::WriteLock::acquire(ws_ref).unwrap();
            let t_flock = Instant::now();
            snap_resume.send(()).unwrap();
            let res = handle.join().unwrap();
            let elapsed = t_flock.elapsed();
            drop(flock);
            (res, elapsed)
        });

        let err = res.expect_err("contended write.lock must time out");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            flock_wait < Duration::from_millis(100),
            "PR #751 R2 P1: door_observation queueing wait (~100ms) must be debited from \
             140ms wait_remaining so WriteLock::acquire_within times out in ~40ms, not ~140ms \
             (flock_wait={flock_wait:?})"
        );
    }

    // Sub-case 2: attempt 0 queues >= prime_budget (130ms > 100ms) inside
    // `door_observation`'s `door_floor_sweep` commit lock, then hits
    // `PrimeRaced` under an uncontended flock -> `wait_remaining` is exhausted
    // (0), so Attempt 1 must NOT run.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-obs-exhaust-retry");
        std::fs::create_dir_all(&ws).unwrap();
        let a = ws.join("a.md");
        std::fs::write(&a, body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        // Cold memo forces `door_observation` into `door_floor_sweep`.
        let cache = registry.domain_cache(&ws_root.0);

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(100);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        let (sweep_arrived_tx, sweep_arrived_rx) = std::sync::mpsc::channel();
        let (sweep_release_tx, sweep_release_rx) = std::sync::mpsc::channel();
        *registry.pause_in_floor_sweep.lock().unwrap() =
            Some((ws_root.0.clone(), sweep_arrived_tx, sweep_release_rx));

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let res = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            sweep_arrived_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked before door_floor_sweep commit lock");
            let memo_guard = cache.lock().unwrap();
            sweep_release_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(130));
            drop(memo_guard);

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after PrimeSnapshot");
            std::fs::write(&a, body("a.md", 1)).unwrap();
            let _ = observe(reg_ref, ws_ref, &cache);
            snap_resume.send(()).unwrap();

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after memo observation");
            std::fs::write(&a, body("a.md", 2)).unwrap();
            memo_resume.send(()).unwrap();

            handle.join().unwrap()
        });

        let err = res.expect_err(
            "PR #751 R2 P1: door_observation queueing wait exhausting prime_budget must \
             prevent Attempt-1 PrimeRaced retry and return WorkspaceBusy",
        );
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
    }

    // Sub-case 3: slow off-lock O(corpus) `door_floor_sweep` walk (120ms > 80ms
    // `prime_budget`) is NOT debited from `wait_remaining`, so Attempt 0's
    // `PrimeRaced` still retries on Attempt 1 and succeeds.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-floor-walk-not-debited");
        std::fs::create_dir_all(&ws).unwrap();
        let a = ws.join("a.md");
        std::fs::write(&a, body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        // Cold memo (never observed yet) forces `door_observation` into `door_floor_sweep`.
        let cache = registry.domain_cache(&ws_root.0);

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(80);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        let (sweep_arrived_tx, sweep_arrived_rx) = std::sync::mpsc::channel();
        let (sweep_release_tx, sweep_release_rx) = std::sync::mpsc::channel();
        *registry.pause_in_floor_sweep.lock().unwrap() =
            Some((ws_root.0.clone(), sweep_arrived_tx, sweep_release_rx));

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let (memo_announce, memo_announced) = std::sync::mpsc::channel();
        let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
        *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

        let res = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            sweep_arrived_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after off-lock floor sweep walk");
            std::thread::sleep(Duration::from_millis(120));
            sweep_release_tx.send(()).unwrap();

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after PrimeSnapshot");
            std::fs::write(&a, body("a.md", 1)).unwrap();
            let _ = observe(reg_ref, ws_ref, &cache);
            snap_resume.send(()).unwrap();

            memo_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after memo observation");
            std::fs::write(&a, body("a.md", 2)).unwrap();
            memo_resume.send(()).unwrap();

            handle.join().unwrap()
        });

        res.expect(
            "PR #751 R2 P1: slow off-lock door_floor_sweep walk exceeding prime_budget must NOT \
             be debited from wait_remaining or suppress Attempt-1 PrimeRaced retry",
        );
    }

    // Sub-case 4 (advisory P2, `ring.rs:3735`): when `Work::Prime`'s
    // `WriteLock::acquire_within` returns `WouldBlock` after an `R1 -> R2` swap
    // occurred mid-wait, `cycle_locked` calls `retire_if_published_root_invalid`
    // before returning `WorkspaceBusy`.
    {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws-prime-wouldblock-retire");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let cache = registry.domain_cache(&ws_root.0);
        let _ = observe(&registry, &ws_root, &cache);
        let (_, live_feed_r1) = registry.published_memo(&ws_root.0).unwrap();
        let live_feed_r1 = live_feed_r1.expect("live feed R1");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        live_feed_r1.set_drop_root_self(true);

        let mut ring = WorkspaceRing::new(&ws_root);
        ring.prime_budget = Duration::from_millis(80);
        let ring = Arc::new(ring);
        let _sub = ring.subscribe();

        let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
        let moved = dir.path().join("ws-prime-wouldblock-retire-old");
        let res = std::thread::scope(|scope| {
            let ring_ref = &ring;
            let ws_ref = &ws_root;
            let reg_ref = &registry;
            let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

            snap_announced
                .recv_timeout(Duration::from_secs(10))
                .expect("attempt 0 parked after PrimeSnapshot");
            let lock_r1 = fs::WriteLock::acquire(ws_ref).unwrap();
            snap_resume.send(()).unwrap();
            // Let cycle_locked pass its pre-flock still_matches check and enter
            // WriteLock::acquire_within against lock_r1.
            std::thread::sleep(Duration::from_millis(15));
            std::fs::rename(&ws_ref.0, &moved).unwrap();
            std::fs::create_dir_all(&ws_ref.0).unwrap();
            std::fs::write(ws_ref.0.join("b.md"), body("b.md", 0)).unwrap();
            let lock_r2 = fs::WriteLock::acquire(ws_ref).unwrap();

            let res = handle.join().unwrap();
            drop(lock_r2);
            drop(lock_r1);
            res
        });

        let err = res.expect_err("contended WriteLock::acquire_within must return WorkspaceBusy");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            live_feed_r1.root_lost(),
            "PR #751 R2 P2 (ring.rs:3735): Work::Prime WriteLock::acquire_within WouldBlock \
             must retire stale R1 published root before returning WorkspaceBusy"
        );
    }
}

/// PR #751 R3 P1 (`crates/registry/src/registry.rs:2181`):
/// `door_observation_with_wait` passes `ApplyMode::SkipOnSweepFloor` into
/// `apply_pending_and_lock_timed`; the initial `Mutex<DomainCache>` wait in
/// that arm must use `lock_within_timed` so contention on `cache` is recorded
/// in `obs_wait` and debited from `cycle_prime`'s `wait_remaining`.
#[cfg(unix)]
#[test]
fn pr751_r3_p1_skip_on_sweep_floor_initial_memo_lock_debited() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws-skip-sweep-floor-lock-debit");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let cache = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache);
    assert!(
        registry
            .published_memo(&ws_root.0)
            .is_some_and(|(_, feed)| feed.is_some()),
        "precondition: watcher started so SkipOnSweepFloor path executes"
    );

    let (res, obs_wait) = std::thread::scope(|scope| {
        let reg_ref = &registry;
        let ws_ref = &ws_root;
        let cache_ref = &cache;
        let memo_guard = cache.lock().unwrap();
        let handle = scope.spawn(move || {
            reg_ref.door_observation_with_wait(
                &ws_ref.0,
                cache_ref,
                crate::registry::DOOR_COOKIE_TIMEOUT,
                true,
            )
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(memo_guard);
        handle.join().unwrap()
    });

    res.expect("door_observation_with_wait must succeed once memo lock is released");
    assert!(
        obs_wait >= Duration::from_millis(80),
        "PR #751 R3 P1 (registry.rs:2181): SkipOnSweepFloor initial Mutex<DomainCache> wait \
         (~120ms) must be recorded in door_observation_with_wait's queueing_wait \
         (obs_wait={obs_wait:?})"
    );
}

/// PR #751 R4 P1 (Row 6, `ring.rs:2868-2871` / `registry.rs:10019-10025`):
/// On `cycle_prime` `attempt > 0`, `obs_timeout` is truncated to
/// `wait_remaining.min(DOOR_COOKIE_TIMEOUT)` (well below `DOOR_COOKIE_TIMEOUT`).
/// A cookie timeout on that truncated retry budget MUST use `cookie_probe`
/// (`doubt_on_timeout = false`) so it never collapses a healthy shared feed
/// (`RescanCause::CookieTimeout`) or arms the 60s `COOKIE_HOLDOFF`.
#[cfg(unix)]
#[test]
fn pr751_r4_p1_cycle_prime_retry_cookie_timeout_does_not_arm_holdoff() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws-prime-retry-cookie-no-holdoff");
    std::fs::create_dir_all(&ws).unwrap();
    let a = ws.join("a.md");
    std::fs::write(&a, body("a.md", 0)).unwrap();
    let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = crate::in_process_registry(&config).unwrap();
    let ws_root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    let cache = registry.domain_cache(&ws_root.0);
    let _ = observe(&registry, &ws_root, &cache);
    let (_, live_feed) = registry.published_memo(&ws_root.0).unwrap();
    let live_feed = live_feed.expect("precondition: healthy live watcher started");
    assert_eq!(
        live_feed.vouch_state(),
        crate::feed::VouchProbe::Vouched,
        "precondition: healthy feed starts Vouched"
    );

    let mut ring = WorkspaceRing::new(&ws_root);
    ring.prime_budget = Duration::from_millis(60);
    let ring = Arc::new(ring);
    let _sub = ring.subscribe();

    let (snap_announced, snap_resume) = ring.pause_next_prime_snapshot();
    let (memo_announce, memo_announced) = std::sync::mpsc::channel();
    let (memo_resume, memo_resumed) = std::sync::mpsc::channel();
    *ring.pause_after_memo_observation.lock().unwrap() = Some((memo_announce, memo_resumed));

    let res = std::thread::scope(|scope| {
        let ring_ref = &ring;
        let ws_ref = &ws_root;
        let reg_ref = &registry;
        let handle = scope.spawn(move || ring_ref.prime(ws_ref, reg_ref));

        snap_announced
            .recv_timeout(Duration::from_secs(10))
            .expect("attempt 0 parked after PrimeSnapshot");
        std::fs::write(&a, body("a.md", 1)).unwrap();
        let _ = observe(reg_ref, ws_ref, &cache);
        snap_resume.send(()).unwrap();

        memo_announced
            .recv_timeout(Duration::from_secs(10))
            .expect("attempt 0 parked after memo observation");
        // Trigger PrimeRaced on attempt 0 and pause feed event delivery so
        // attempt 1's truncated (~60ms) cookie wait times out.
        std::fs::write(&a, body("a.md", 2)).unwrap();
        let event_pause = live_feed.pause_event_delivery();
        memo_resume.send(()).unwrap();

        let res = handle.join().unwrap();
        drop(event_pause);
        res
    });

    // Exhausting `wait_remaining` on the paused retry cookie wait returns
    // `WorkspaceBusy` (or succeeds if unpaused early); either way, the
    // truncated attempt > 0 cookie timeout MUST NEVER collapse the shared
    // healthy feed or arm the 60s COOKIE_HOLDOFF.
    if let Err(err) = res {
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
    }
    assert_eq!(
        live_feed.vouch_state(),
        crate::feed::VouchProbe::Vouched,
        "PR #751 R4 P1 (Row 6): truncated attempt > 0 cookie timeout must use cookie_probe \
         (doubt_on_timeout = false) and NEVER collapse the shared feed or arm 60s COOKIE_HOLDOFF"
    );
}

/// Older P1 `flush-drain-only-replaced-root-wedge P1` (`ring.rs:1829-1833`):
/// When a workspace primed on `R1` with open `R1` holes/debt has its root
/// replaced `R1 -> R2` and `R2` has a persistent `.meridian` fault (regular
/// file / read-only dir) so phase-1 puts it in `skipped_io`, quiesced phase-2
/// `flush_drain_only` must check `!disk_matches_ring_root` BEFORE
/// `require_published_cache` and attempt bounded `LiveOnly` abandon under
/// `R2`'s flock — surfacing `IoError` (never wedging daemon succession in
/// `WorkspaceBusy`) when `R2/.meridian` is persistently broken, and cleanly
/// abandoning stale `R1` holes + returning `WorkspaceBusy` (non-wedging on
/// retry) when `R2/.meridian` is healthy.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn flush_drain_only_replaced_root_broken_meridian_returns_io_error_not_busy() {
    // Sub-case A: R1 -> R2 with broken R2/.meridian and retired R1 cache -> IoError (never WorkspaceBusy).
    {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        assert!(world.ring.has_untold(), "precondition: R1 open hole exists");

        let moved = world.root.0.with_file_name("ws-fdo-broken-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
        std::fs::write(world.root.0.join(".meridian"), b"not-a-dir").unwrap();
        let _ = world
            .registry
            .retire_if_published_root_invalid(&world.root.0);

        let err = world
            .ring
            .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
            .expect_err("flush_drain_only on replaced root with broken .meridian must fail");
        assert_eq!(
            err.code,
            ErrorCode::IoError,
            "flush-drain-only-replaced-root-wedge P1 (Sub-case A): skipped_io replaced root \
             with persistent .meridian fault must return IoError (never wedge quiesce in \
             WorkspaceBusy); got {err:?}"
        );
    }

    // Sub-case B: R1 -> R2 with broken R2/.meridian AND concurrently re-warmed Cache(R2) -> IoError.
    {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        assert!(world.ring.has_untold(), "precondition: R1 open hole exists");

        let moved = world.root.0.with_file_name("ws-fdo-rewarmed-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
        let _ = world
            .registry
            .retire_if_published_root_invalid(&world.root.0);
        let cache_r2 = world.registry.domain_cache(&world.root.0);
        let _ = observe(&world.registry, &world.root, &cache_r2);
        let _ = std::fs::remove_dir_all(world.root.0.join(".meridian"));
        std::fs::write(world.root.0.join(".meridian"), b"not-a-dir").unwrap();

        let err = world
            .ring
            .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
            .expect_err("flush_drain_only with re-warmed Cache(R2) and broken .meridian must fail");
        assert_eq!(
            err.code,
            ErrorCode::IoError,
            "flush-drain-only-replaced-root-wedge P1 (Sub-case B, re-warmed R2): must return \
             IoError, not WorkspaceBusy; got {err:?}"
        );
    }

    // Sub-case B2: R1 -> R2 with broken R2/.meridian and UNRETIRED stale Cache(R1) -> IoError on first call.
    {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        assert!(world.ring.has_untold(), "precondition: R1 open hole exists");

        let moved = world.root.0.with_file_name("ws-fdo-unretired-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
        std::fs::write(world.root.0.join(".meridian"), b"not-a-dir").unwrap();

        let err = world
            .ring
            .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
            .expect_err("flush_drain_only with unretired R1 cache and broken .meridian must fail");
        assert_eq!(
            err.code,
            ErrorCode::IoError,
            "flush-drain-only-replaced-root-wedge P1 (Sub-case B2, unretired R1 cache): must \
             retire stale R1 cache pre-flock and return IoError immediately; got {err:?}"
        );
    }

    // Sub-case C: R1 -> R2 with healthy R2/.meridian -> abandons dead R1 holes cleanly under R2
    // flock and returns WorkspaceBusy (non-wedging: direct retry returns Ok(false)).
    {
        let mut world = World::new(false);
        let _ = numbered_review(&mut world);
        assert!(world.ring.has_untold(), "precondition: R1 open hole exists");
        let seq_before = world.ring.seq();

        let moved = world.root.0.with_file_name("ws-fdo-healthy-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
        let _ = world
            .registry
            .retire_if_published_root_invalid(&world.root.0);

        let err = world
            .ring
            .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
            .expect_err(
                "flush_drain_only on replaced healthy R2 must refuse once after abandoning",
            );
        assert_eq!(
            err.code,
            ErrorCode::WorkspaceBusy,
            "healthy replaced R2 must return WorkspaceBusy once so phase 1 can reconcile R2; got {err:?}"
        );
        assert!(
            world.ring.frames_after(seq_before).is_empty(),
            "abandoned dead R1 holes must emit zero cross-root frames"
        );
        assert!(
            !world.ring.has_untold_or_debt(),
            "dead R1 holes and debt must be cleared after LiveOnly abandon"
        );
        let retry = world
            .ring
            .flush_drain_only(&world.root, &world.registry, Duration::from_secs(2))
            .expect("retry after abandoning dead R1 holes must succeed");
        assert!(!retry, "abandoned dead R1 holes must emit nothing on retry");
    }

    // Sub-case D (E2E): full handover prepare_subscribed_rings_unquiesced ->
    // flush_subscribed_rings on a replaced root with persistently broken R2/.meridian
    // and live R1 hole must route into skipped_io and succeed without wedging quiesce.
    {
        let mut world = World::new(false);
        arm_hook(&world);
        world.ring = world.registry.ring(&world.root.0);
        world.sub = Some(world.registry.subscribe(&world.root.0));
        world.ring.prime(&world.root, &world.registry).unwrap();
        std::fs::write(world.root.0.join(THEIRS), card("review")).unwrap();
        land_burst(&mut world);
        world.put_at("notes/b.md", 0).unwrap();
        assert!(world.ring.has_untold(), "precondition: R1 open hole exists");

        let moved = world.root.0.with_file_name("ws-fdo-e2e-old");
        std::fs::rename(&world.root.0, &moved).unwrap();
        std::fs::create_dir_all(&world.root.0).unwrap();
        std::fs::write(world.root.0.join("b.md"), body("b.md", 0)).unwrap();
        std::fs::write(world.root.0.join(".meridian"), b"not-a-dir").unwrap();

        let prepared = world
            .registry
            .prepare_subscribed_rings_unquiesced()
            .expect("phase 1 must route persistently broken R2/.meridian into skipped_io");
        assert!(
            prepared.skipped_io.contains(&world.root.0),
            "broken replaced R2/.meridian must land in prepared.skipped_io"
        );
        let flushed = world
            .registry
            .flush_subscribed_rings(Instant::now() + Duration::from_secs(2), &prepared);
        assert!(
            flushed.is_ok(),
            "phase 2 flush_subscribed_rings must NOT wedge quiesce in WorkspaceBusy on \
             skipped_io broken replaced root; got {flushed:?}"
        );
    }
}
