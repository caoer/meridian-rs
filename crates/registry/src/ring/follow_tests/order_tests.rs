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
        let live = usize::from(subscribed);
        world.ring.subscribers.fetch_add(live, Ordering::SeqCst);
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
    world.ring.subscribers.fetch_add(1, Ordering::SeqCst);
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
/// of the burst was overtaken when the first cycle gave up.
#[test]
fn a_hook_sees_the_change_after_a_cycle_that_gave_up() {
    let mut world = World::new(false);
    let (root, seq) = numbered_review(&mut world);
    world.put_at("a.md", world.files["a.md"]).unwrap();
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
