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
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_after_stage.lock().unwrap() = Some((announce, resumed));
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
        let set = |path: &str, key: &str, value: &str| {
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
        };
        let doors = || {
            set("tasks/ours.md", "status", "review");
            set("tasks/theirs.md", "owner", "alice");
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
