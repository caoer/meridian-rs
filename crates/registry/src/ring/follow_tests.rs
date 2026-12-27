//! The follow step's equivalence gate (merkle-spec §6.1, §6.7): over a
//! randomized history of write-door commits, edits made behind the engine,
//! reader observations, detect cycles and primes, a ring whose follow step
//! classifies the overlay journal's movers tells the frames, and keeps the
//! baseline roots, of a ring that classifies the memo's whole leaf view.

use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use wire_serve::write::{CreateArgs, RemoveArgs, ResidentDoor, SpliceArgs};

mod order_tests;
mod outside_first_tests;

const DOMAIN_CONFIG: &str = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";

/// xorshift64: the history is a pure function of the seed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(n).unwrap()).unwrap()
    }
}

/// How the memo takes in a change made behind the engine.
#[derive(Debug, Clone, Copy)]
enum Absorb {
    /// A borrow applies the feed's pending set ([`crate::feed::apply`]).
    Feed,
    /// A reader makes a full observation.
    Observation,
    /// The feed's re-baseline rung swaps in a fresh memo.
    Rebaseline,
    /// A borrow applies the change, then a pending path it cannot read; no
    /// observation lands before the commit.
    Unreadable,
}

/// A change behind the engine, made and absorbed into the shared memo while
/// a write door is between its chain head and its commit.
#[derive(Debug, Clone, Copy)]
struct MidDoor {
    rel: &'static str,
    /// The bytes it lands; `None` unlinks the file.
    bytes: Option<&'static str>,
    absorb: Absorb,
}

/// One workspace under one registry, and what the test knows of its files:
/// each managed file's version, which its body spells.
struct World {
    _dir: tempfile::TempDir,
    root: fs::WorkspaceRoot,
    registry: crate::Registry,
    ring: Arc<WorkspaceRing>,
    sub: Option<SubGuard>,
    whole: bool,
    files: BTreeMap<String, u32>,
    born: usize,
    delivered: u64,
    journal_follows: usize,
    trace: Vec<String>,
    /// Armed for the next door call that reads a chain head.
    mid_door: std::cell::Cell<Option<MidDoor>>,
}

fn body(rel: &str, version: u32) -> String {
    format!("# {rel}\n\n- item v{version} ^t1\n")
}

impl World {
    fn new(whole: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let mut files = BTreeMap::new();
        for rel in [
            "a.md",
            "notes/b.md",
            "notes/c.md",
            "drafts/x.md",
            "drafts/y.md",
        ] {
            let path = ws.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body(rel, 0)).unwrap();
            files.insert(rel.to_owned(), 0);
        }
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let root = fs::WorkspaceRoot(std::fs::canonicalize(ws).unwrap());
        let mut world = World {
            ring: Arc::new(WorkspaceRing::new(&root)),
            sub: None,
            _dir: dir,
            root,
            registry,
            whole,
            files,
            born: 0,
            delivered: 0,
            journal_follows: 0,
            trace: Vec::new(),
            mid_door: std::cell::Cell::new(None),
        };
        world.fresh_ring();
        world.ring.prime(&world.root, &world.registry).unwrap();
        world
    }

    /// A new epoch: the subscriber left and another arrives, unprimed.
    fn fresh_ring(&mut self) {
        self.journal_follows += self.ring.journal_follows.load(Ordering::SeqCst);
        let _ = self.sub.take();
        self.ring = Arc::new(WorkspaceRing::new(&self.root));
        self.sub = Some(self.ring.subscribe());
        self.ring.follow_whole.store(self.whole, Ordering::SeqCst);
        self.delivered = 0;
    }

    /// Drop the live subscriber and clear the redial grace so `read_through()`
    /// is `None` (nobody reads).
    fn unsubscribe(&mut self) {
        let _ = self.sub.take();
        self.ring.handover.lock().unwrap().last_unsubscribed = None;
    }

    /// Replace `probe_budget` on the sole `Arc<WorkspaceRing>` by briefly
    /// dropping and re-acquiring the test's subscriber guard.
    fn set_probe_budget(&mut self, budget: Duration) {
        let _ = self.sub.take();
        Arc::get_mut(&mut self.ring).unwrap().probe_budget = budget;
        self.sub = Some(self.ring.subscribe());
    }

    /// One write door call, as the server's arms make it: the workspace
    /// memo, a [`DoorPlane`] as the sink and as the observation.
    fn door<T>(
        &self,
        call: impl FnOnce(&DoorPlane<'_>, ResidentDoor<'_>) -> Result<T, Box<ErrorBody>>,
    ) -> Result<(), ErrorCode> {
        let cache = self.registry.write_door_cache(&self.root.0);
        let plane = DoorPlane::new(&self.registry, &self.root, &self.ring, &cache);
        let observe = || {
            let head = plane.chain_head()?;
            if let Some(change) = self.mid_door.take() {
                self.land_and_absorb(change);
            }
            Ok(head)
        };
        let supplied = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        call(&plane, supplied).map(|_| ()).map_err(|e| e.code)
    }

    fn land_and_absorb(&self, change: MidDoor) {
        let path = self.root.0.join(change.rel);
        match change.bytes {
            Some(bytes) => std::fs::write(path, bytes).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
        let cache = self.registry.write_door_cache(&self.root.0);
        match change.absorb {
            Absorb::Feed => {
                let pending = crate::feed::Pending::Paths(vec![change.rel.into()]);
                crate::feed::apply(&self.root, &mut cache.lock().unwrap(), pending);
            }
            Absorb::Observation => {
                cache.lock().unwrap().root(&self.root).unwrap();
            }
            Absorb::Rebaseline => {
                let pending = crate::feed::Pending::All(crate::feed::RescanCause::InstanceChange);
                let applied = crate::feed::apply(&self.root, &mut cache.lock().unwrap(), pending);
                assert!(matches!(applied, crate::feed::Applied::Rebaselined(_)));
            }
            Absorb::Unreadable => {
                std::fs::create_dir(self.root.0.join("folder.md")).unwrap();
                let pending =
                    crate::feed::Pending::Paths(vec![change.rel.into(), "folder.md".into()]);
                let applied = crate::feed::apply(&self.root, &mut cache.lock().unwrap(), pending);
                let cause = crate::feed::RescanCause::UnreadableMember;
                assert_eq!(applied, crate::feed::Applied::Sweep(cause));
            }
        }
    }

    fn put(&mut self, rel: &str) -> Result<(), ErrorCode> {
        let version = self.files[rel];
        let done = self.put_at(rel, version);
        if done.is_ok() {
            self.files.insert(rel.to_owned(), version + 1);
        }
        done
    }

    /// Move `rel` from `version` to the next through a write door.
    fn put_at(&self, rel: &str, version: u32) -> Result<(), ErrorCode> {
        let args = SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path(rel.to_owned()),
            origin: wire_serve::guard::Origin::Wire,
            actor: Some("alice".to_owned()),
            now: Some("2026-08-15T00:00:00Z".to_owned()),
            receipt: None,
            if_root: None,
            dry: false,
            force: true,
            edits: vec![wire::Edit {
                target: wire::SecRef::Anchor {
                    anchor: "t1".to_owned(),
                },
                edit: wire::EditShape::Match {
                    old: format!("v{version}"),
                    new: format!("v{}", version + 1),
                },
                if_node_rev: None,
            }],
            plan_edits: Vec::new(),
            pin: None,
            fields: BTreeMap::default(),
        };
        self.door(|plane, supplied| {
            wire_serve::write::splice(&self.root, Some(plane), &args, &[], Some(supplied))
        })
    }

    fn create(&mut self, rel: &str, body: String) -> Result<(), ErrorCode> {
        let args = CreateArgs {
            id: None,
            path: wire::Path(rel.to_owned()),
            body,
            actor: Some("alice".to_owned()),
            now: Some("2026-08-15T00:00:00Z".to_owned()),
            if_root: None,
            dry: false,
            fields: BTreeMap::default(),
            props: BTreeMap::default(),
        };
        self.door(|plane, supplied| {
            wire_serve::write::create_with_cache(
                &self.root,
                Some(plane),
                &args,
                &[],
                Some(supplied),
            )
        })
    }

    fn remove(&mut self, rel: &str) -> Result<(), ErrorCode> {
        let rev = fs::load(&self.root, Path::new(rel))
            .unwrap()
            .root
            .node_rev
            .0;
        let args = RemoveArgs {
            id: None,
            path: wire::Path(rel.to_owned()),
            if_file_rev: Some(wire::NodeRev(rev)),
            actor: Some("alice".to_owned()),
            now: Some("2026-08-15T00:00:00Z".to_owned()),
            if_root: None,
            dry: false,
        };
        self.door(|plane, supplied| {
            wire_serve::write::remove_with_cache(
                &self.root,
                Some(plane),
                &args,
                &[],
                Some(supplied),
            )
        })
    }

    fn some_file(&self, rng: &mut Rng) -> Option<String> {
        let at = rng.below(self.files.len().max(1));
        self.files.keys().nth(at).cloned()
    }

    fn new_file(&mut self) -> String {
        self.born += 1;
        let dir = ["", "notes/", "drafts/"][self.born % 3];
        format!("{dir}n{}.md", self.born)
    }

    /// One step of the history, chosen by `rng` from what the test knows.
    fn step(&mut self, rng: &mut Rng) {
        let what = match rng.below(16) {
            choice @ 0..=7 => self.through_a_door(choice, rng),
            choice @ 8..=11 => self.behind_the_engine(choice, rng),
            12 => {
                let cache = self.registry.domain_cache(&self.root.0);
                observe(&self.registry, &self.root, &cache);
                "a reader observes".to_owned()
            }
            13 | 14 => format!(
                "detect cycle: {:?}",
                self.ring
                    .cycle_now(&self.root, &self.registry)
                    .map_err(|e| e.code)
            ),
            _ if rng.below(2) == 0 => {
                self.fresh_ring();
                "the subscriber leaves".to_owned()
            }
            _ => format!(
                "prime: {:?}",
                self.ring
                    .prime(&self.root, &self.registry)
                    .map_err(|e| e.code)
            ),
        };
        self.record(&what);
    }

    /// A commit through a write door: a put, a birth, a death, or the domain
    /// config landing or leaving (the membership overlay).
    fn through_a_door(&mut self, choice: usize, rng: &mut Rng) -> String {
        let config = fs::domain::DOMAIN_CONFIG_PATH;
        match choice {
            0..=4 => match self.some_file(rng) {
                Some(rel) => format!("put {rel}: {:?}", self.put(&rel)),
                None => "put: no file".to_owned(),
            },
            5 => {
                let rel = self.new_file();
                let born = self.create(&rel, body(&rel, 0));
                if born.is_ok() {
                    self.files.insert(rel.clone(), 0);
                }
                format!("create {rel}: {born:?}")
            }
            6 => match self.some_file(rng) {
                Some(rel) => {
                    let gone = self.remove(&rel);
                    if gone.is_ok() {
                        self.files.remove(&rel);
                    }
                    format!("remove {rel}: {gone:?}")
                }
                None => "remove: no file".to_owned(),
            },
            _ if self.root.0.join(config).exists() => {
                format!("config remove: {:?}", self.remove(config))
            }
            _ => format!(
                "config create: {:?}",
                self.create(config, DOMAIN_CONFIG.to_owned())
            ),
        }
    }

    /// A change no door made: a rewrite, a birth or an unlink on disk.
    fn behind_the_engine(&mut self, choice: usize, rng: &mut Rng) -> String {
        if choice == 10 {
            let rel = self.new_file();
            let path = self.root.0.join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body(&rel, 0)).unwrap();
            self.files.insert(rel.clone(), 0);
            return format!("birth behind the engine {rel}");
        }
        let Some(rel) = self.some_file(rng) else {
            return "behind the engine: no file".to_owned();
        };
        if choice == 11 {
            std::fs::remove_file(self.root.0.join(&rel)).unwrap();
            self.files.remove(&rel);
            return format!("unlink behind the engine {rel}");
        }
        let version = self.files[&rel] + 1;
        std::fs::write(self.root.0.join(&rel), body(&rel, version)).unwrap();
        self.files.insert(rel.clone(), version);
        format!("edit behind the engine {rel}")
    }

    /// The step's observable outcome: the frames it put on the ring and the
    /// baseline root it left.
    fn record(&mut self, what: &str) {
        let frames = self.ring.frames_after(self.delivered);
        if let Some(last) = frames.last() {
            self.delivered = last.delta.seq;
        }
        let baseline = self.ring.state().watch.root().cloned();
        self.trace.push(format!(
            "{what}\n  frames {frames:#?}\n  baseline {baseline:?}"
        ));
    }
}

/// One seeded history under one follow step; returns its trace and how many
/// follow steps classified the journal's movers.
fn history(seed: u64, whole: bool) -> (Vec<String>, usize) {
    let mut world = World::new(whole);
    let mut rng = Rng(seed);
    for _ in 0..48 {
        world.step(&mut rng);
    }
    // Close on a floor cycle over an edit behind the engine: it classifies
    // the memo's whole leaf view against the baseline, so a baseline member
    // an earlier follow step left stale is told here.
    world.ring.prime(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join("closing.md"), "# Closing\n").unwrap();
    let told = world.ring.cycle_now(&world.root, &world.registry);
    world.record(&format!("closing cycle: {:?}", told.map_err(|e| e.code)));
    world.fresh_ring();
    (world.trace, world.journal_follows)
}

#[test]
fn a_follow_step_on_the_journal_tells_what_the_whole_leaf_view_tells() {
    let mut journal_follows = 0;
    for seed in [1, 2, 3, 5, 8, 13, 21, 34] {
        let (by_journal, taken) = history(seed, false);
        let (by_leaf_view, untaken) = history(seed, true);
        assert_eq!(untaken, 0, "the oracle classifies the whole leaf view");
        for (step, (journal, whole)) in by_journal.iter().zip(&by_leaf_view).enumerate() {
            assert_eq!(journal, whole, "seed {seed}, step {step}");
        }
        assert_eq!(by_journal.len(), by_leaf_view.len(), "seed {seed}");
        journal_follows += taken;
    }
    assert!(
        journal_follows >= 40,
        "the histories must exercise the journal's follow step, took it {journal_follows} times"
    );
}

/// A change behind the engine that the memo absorbs between a door's chain
/// head and its commit (merkle-spec §6.1, §6.7): the commit's frame spans its
/// own leaves alone, and the detector tells the other change once, in its own
/// actor-absent frame chained onto the commit's.
#[test]
fn a_change_absorbed_inside_a_door_is_told_after_the_commit() {
    type Door = fn(&mut World) -> Result<(), ErrorCode>;
    let doors: [(&str, Door); 3] = [
        ("a.md", |world| world.put("a.md")),
        ("born.md", |world| {
            world.create("born.md", body("born.md", 0))
        }),
        ("notes/c.md", |world| world.remove("notes/c.md")),
    ];
    let changes = [
        ("notes/b.md", Some("# Edited behind the engine\n")),
        ("late/new.md", Some("# Born behind the engine\n")),
        ("notes/b.md", None),
    ];
    for (own, door) in doors {
        for (rel, bytes) in changes {
            for absorb in [
                Absorb::Feed,
                Absorb::Observation,
                Absorb::Rebaseline,
                Absorb::Unreadable,
            ] {
                let case = format!("{own} against {rel} {bytes:?} by {absorb:?}");
                let mut world = World::new(false);
                std::fs::create_dir_all(world.root.0.join("late")).unwrap();
                let start = world.ring.state().watch.root().cloned().unwrap();
                world.mid_door.set(Some(MidDoor { rel, bytes, absorb }));
                door(&mut world).unwrap();
                assert!(world.mid_door.take().is_none(), "{case}: the race ran");
                world.ring.cycle_now(&world.root, &world.registry).unwrap();

                let frames = world.ring.frames_after(0);
                let told: Vec<(Option<&str>, Vec<&str>)> = frames
                    .iter()
                    .map(|frame| {
                        let files = &frame.delta.files;
                        (
                            frame.delta.actor.as_deref(),
                            files.iter().map(|file| file.path.0.as_str()).collect(),
                        )
                    })
                    .collect();
                assert_eq!(
                    told,
                    [(Some("alice"), vec![own]), (None, vec![rel])],
                    "{case}"
                );
                let disk = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
                assert_eq!(frames[0].delta.root_before, start, "{case}");
                assert_eq!(
                    frames[1].delta.root_before, frames[0].delta.root_after,
                    "{case}"
                );
                assert_eq!(frames[1].delta.root_after, disk, "{case}");
            }
        }
    }
}

/// The actor and the paths of every frame on `ring`.
fn told_on(ring: &WorkspaceRing) -> Vec<(Option<String>, Vec<String>)> {
    ring.frames_after(0)
        .into_iter()
        .map(|frame| {
            let files = frame.delta.files.into_iter().map(|file| file.path.0);
            (frame.delta.actor, files.collect())
        })
        .collect()
}

/// A domain config edited behind the engine inside a door, absorbed by a
/// reader or only on disk: the commit's follow step leaves the baseline's
/// scope where it was, so the detector's frame carries the `rescope`
/// (wire-contract § A.9).
#[test]
fn a_config_edit_inside_a_door_is_told_with_its_rescope() {
    for absorb in [Absorb::Observation, Absorb::Feed] {
        let mut world = World::new(false);
        std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
        world.mid_door.set(Some(MidDoor {
            rel: fs::domain::DOMAIN_CONFIG_PATH,
            bytes: Some(DOMAIN_CONFIG),
            absorb,
        }));
        world.put("a.md").unwrap();
        world.ring.cycle_now(&world.root, &world.registry).unwrap();

        let frames = world.ring.frames_after(0);
        assert_eq!(frames.len(), 2, "{absorb:?}: {frames:#?}");
        assert_eq!(frames[0].rescope, None, "{absorb:?}");
        let rescope = frames[1].rescope.as_ref();
        let rescope = rescope.unwrap_or_else(|| panic!("{absorb:?}: {:#?}", frames[1]));
        assert_eq!(rescope.cause.0, fs::domain::DOMAIN_CONFIG_PATH);
        assert_eq!(rescope.unattested, 2, "{absorb:?}: both drafts left");
        assert_eq!(
            frames[1].delta.files[0].path.0,
            fs::domain::DOMAIN_CONFIG_PATH,
            "{absorb:?}: the cause rides first"
        );
    }
}

/// A config edit on disk alone while a door's settle step tells another
/// change: that frame carries no `rescope`, and the frame that tells the
/// config does.
#[test]
fn a_config_edit_on_disk_alone_rides_its_own_frame() {
    let mut world = World::new(false);
    std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
    std::fs::write(world.root.0.join("late.md"), "# Born behind the engine\n").unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    observe(&world.registry, &world.root, &cache);
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    std::fs::write(world.root.0.join(config), DOMAIN_CONFIG).unwrap();
    world.put("a.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = world.ring.frames_after(0);
    let told = told_on(&world.ring);
    assert_eq!(told.len(), 3, "{frames:#?}");
    assert_eq!(told[0], (None, vec!["late.md".to_owned()]));
    assert_eq!(told[1], (Some("alice".to_owned()), vec!["a.md".to_owned()]));
    assert_eq!(told[2].1[0], config);
    let causes: Vec<_> = frames
        .iter()
        .map(|frame| {
            frame
                .rescope
                .as_ref()
                .map(|rescope| rescope.cause.0.as_str())
        })
        .collect();
    assert_eq!(causes, [None, None, Some(config)]);
}

/// A config a door commits moves the baseline's scope with it, also when the
/// config's own rules keep it out of the hash domain: the next outside change
/// is told by name and carries no `rescope`.
#[test]
fn a_committed_config_claims_no_later_frame() {
    let ignores_itself = "---\nignore:\n  - \"drafts/**\"\n  - \"meridian/**\"\n---\n# Domain\n";
    for config in [DOMAIN_CONFIG, ignores_itself] {
        let mut world = World::new(false);
        let rel = fs::domain::DOMAIN_CONFIG_PATH;
        world.create(rel, config.to_owned()).unwrap();
        std::fs::write(world.root.0.join("late.md"), "# Born behind the engine\n").unwrap();
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let frames = world.ring.frames_after(0);
        assert_eq!(frames.len(), 2, "{config}: {frames:#?}");
        assert_eq!(frames[1].rescope, None, "{config}");
        assert_eq!(
            told_on(&world.ring)[1],
            (None, vec!["late.md".to_owned()]),
            "{config}"
        );
    }
}

/// A config whose rules move no leaf (it ignores only itself) still moves the
/// baseline's scope with the commit that lands it and the one that removes it:
/// the next outside birth is told by name and carries no `rescope`.
#[test]
fn a_committed_config_that_moves_no_leaf_claims_no_later_frame() {
    let ignores_only_itself = "---\nignore:\n  - \"meridian/**\"\n---\n# Domain\n";
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    let late = |world: &World, rel: &str| {
        let seen = world.ring.frames_after(0).len();
        std::fs::write(world.root.0.join(rel), "# Born behind the engine\n").unwrap();
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let frames = world.ring.frames_after(0);
        assert_eq!(frames.len(), seen + 1, "{rel}: {frames:#?}");
        assert_eq!(frames[seen].rescope, None, "{rel}");
        assert_eq!(told_on(&world.ring)[seen], (None, vec![rel.to_owned()]));
    };
    world
        .create(config, ignores_only_itself.to_owned())
        .unwrap();
    late(&world, "late.md");
    world.remove(config).unwrap();
    late(&world, "later.md");
}

/// Drops every rule of the domain config: a value on the `ignore:` line opens
/// no list.
fn drop_the_rules_edit() -> wire::Edit {
    wire::Edit {
        target: wire::SecRef::FmKey {
            fm_key: "ignore".to_owned(),
        },
        edit: wire::EditShape::Put {
            at: wire::PutAt::Upsert,
            text: "none".to_owned(),
        },
        if_node_rev: None,
    }
}

/// [`drop_the_rules_edit`] through a write door.
fn drop_the_rules(world: &World) {
    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(fs::domain::DOMAIN_CONFIG_PATH.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some("alice".to_owned()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: vec![drop_the_rules_edit()],
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::default(),
    };
    world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &args, &[], Some(supplied))
        })
        .unwrap();
    let scope = fs::domain::Scope::load(&world.root).unwrap();
    assert_eq!(scope.domain, fs::domain::Scope::builtin().domain);
}

/// A door that drops an ignore rule admits files its commit did not read. No
/// later read is vouched without them, subscriber or not.
#[test]
fn a_door_that_widens_the_domain_leaves_no_vouched_root_without_the_admitted() {
    let mut world = World::new(false);
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let cache = world.registry.domain_cache(&world.root.0);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    observe(&world.registry, &world.root, &cache);
    drop_the_rules(&world);
    let served = observe(&world.registry, &world.root, &cache);
    assert_eq!(served.0, fs::domain_snapshot(&world.root).unwrap().1.0);
}

/// A config a door lands is folded under its own rules: one born ignoring
/// itself is no member of its commit's `root_after`, and one that stops
/// ignoring itself is.
#[test]
fn a_config_a_door_lands_is_folded_under_its_own_rules() {
    let ignores_only_itself = "---\nignore:\n  - \"meridian/**\"\n---\n# Domain\n";
    let mut world = World::new(false);
    let root_after_is_the_disk = |world: &World, case: &str| {
        let frames = world.ring.frames_after(0);
        let after = &frames.last().unwrap().delta.root_after;
        let disk = fs::domain_snapshot(&world.root).unwrap().1;
        assert_eq!(after.0, disk.0, "{case}");
    };
    world
        .create(
            fs::domain::DOMAIN_CONFIG_PATH,
            ignores_only_itself.to_owned(),
        )
        .unwrap();
    root_after_is_the_disk(&world, "born ignoring itself");
    drop_the_rules(&world);
    root_after_is_the_disk(&world, "ignoring itself no more");
}

/// A set commit that writes a config and a page only its rules admit: the page
/// is in `root_after` whichever comes first, and no later frame tells it.
#[test]
fn a_set_commit_folds_every_file_under_the_config_it_wrote() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let page = "drafts/x.md";
    for order in [[page, config], [config, page]] {
        let mut world = World::new(false);
        // One draft, so no other admitted file is told later.
        std::fs::remove_file(world.root.0.join("drafts/y.md")).unwrap();
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
        let file = |rel: &str| wire::SpliceFile {
            path: wire::Path(rel.to_owned()),
            edits: vec![if rel == config {
                drop_the_rules_edit()
            } else {
                wire::Edit {
                    target: wire::SecRef::Anchor {
                        anchor: "t1".to_owned(),
                    },
                    edit: wire::EditShape::Match {
                        old: "v0".to_owned(),
                        new: "v1".to_owned(),
                    },
                    if_node_rev: None,
                }
            }],
            plan_edits: Vec::new(),
        };
        let args = wire_serve::write::SpliceSetArgs {
            id: None,
            files: order.iter().map(|rel| file(rel)).collect(),
            origin: wire_serve::guard::Origin::Wire,
            actor: Some("alice".to_owned()),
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
        let frames = world.ring.frames_after(0);
        let disk = fs::domain_snapshot(&world.root).unwrap().1;
        assert_eq!(
            frames.last().unwrap().delta.root_after.0,
            disk.0,
            "{order:?}"
        );
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        assert_eq!(world.ring.frames_after(0).len(), frames.len(), "{order:?}");
    }
}

/// A legacy config is no member, so an outside birth of one can move the scope
/// and no leaf. The feed does not name it; once a full observation has it, the
/// next detect cycle takes the scope, and the next outside birth is told by
/// name and carries no `rescope`.
#[test]
fn a_legacy_config_that_moves_no_leaf_claims_no_later_frame() {
    let world = World::new(false);
    let config = world.root.0.join(fs::domain::CONFIG_FILE_NAME);
    std::fs::write(config, "ignore:\n  - \"nowhere/**\"\n").unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    cache.lock().unwrap().root(&world.root).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(told_on(&world.ring), []);
    std::fs::write(world.root.0.join("late.md"), "# Born behind the engine\n").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(told_on(&world.ring), [(None, vec!["late.md".to_owned()])]);
    assert_eq!(world.ring.frames_after(0)[0].rescope, None);
}

/// A scope that moved and no leaf with it is no quiet corpus: an ordinary
/// detect cycle, whose pre-check the feed vouches, moves the baseline's scope.
/// So does a successor's silent sync that finds its root in place.
#[test]
fn a_scope_that_moved_alone_moves_the_baseline() {
    type Step = fn(&World);
    let steps: [(&str, Step); 2] = [
        ("detect", |world| {
            let root = world.ring.watch_root().unwrap();
            let at = model::MerkleRoot(root.0);
            assert!(world.registry.vouched_quiet(&world.root.0, &at), "vouched");
            {
                let mut state = world.ring.state();
                state.last_detect = None;
                state.next_floor_at = Some(Instant::now() + DETECT_FLOOR_CADENCE);
            }
            world.ring.detect(&world.root, &world.registry).unwrap();
        }),
        ("silent sync", |world| {
            let root = world.ring.watch_root().unwrap();
            let budget = Duration::from_secs(10);
            world
                .ring
                .sync_baseline_silent(&world.root, &world.registry, Some(&root), budget)
                .unwrap();
        }),
    ];
    for (name, step) in steps {
        let world = World::new(false);
        let config = world.root.0.join(fs::domain::CONFIG_FILE_NAME);
        std::fs::write(config, "ignore:\n  - \"nowhere/**\"\n").unwrap();
        let cache = world.registry.domain_cache(&world.root.0);
        cache.lock().unwrap().root(&world.root).unwrap();
        observe(&world.registry, &world.root, &cache);
        step(&world);
        let on_disk = fs::domain::Scope::load(&world.root).unwrap();
        assert_eq!(world.ring.state().watch.scope(), Some(&on_disk), "{name}");
    }
}

/// The backstop compares the config file in effect with its rules: a legacy
/// config that states the built-in rules is another scope.
#[test]
fn the_backstop_notices_a_config_with_the_rules_in_force() {
    let world = World::new(false);
    let config = world.root.0.join(fs::domain::CONFIG_FILE_NAME);
    std::fs::write(config, "ignore: []\n").unwrap();
    let on_disk = fs::domain::Scope::load(&world.root).unwrap();
    assert_eq!(on_disk.domain, fs::domain::Scope::builtin().domain);
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(world.ring.state().watch.scope(), Some(&on_disk));
}

/// A legacy config a reader observed and someone deleted before a door's
/// settle step tells it: the frame names it as the cause, though no config is
/// on disk, and so does the frame that tells its removal.
#[test]
fn a_config_observed_and_then_deleted_is_told_with_its_rescope() {
    let mut world = World::new(false);
    let config = world.root.0.join(fs::domain::CONFIG_FILE_NAME);
    std::fs::write(&config, "ignore:\n  - \"drafts/**\"\n").unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    cache.lock().unwrap().root(&world.root).unwrap();
    std::fs::remove_file(config).unwrap();
    world.put("a.md").unwrap();
    cache.lock().unwrap().root(&world.root).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let frames = world.ring.frames_after(0);
    let rescopes: Vec<_> = frames
        .iter()
        .map(|frame| {
            frame.rescope.as_ref().map(|rescope| {
                (
                    rescope.cause.0.as_str(),
                    rescope.unattested,
                    rescope.attested,
                )
            })
        })
        .collect();
    let cause = fs::domain::CONFIG_FILE_NAME;
    assert_eq!(
        rescopes,
        [Some((cause, 2, 0)), None, Some((cause, 0, 2))],
        "{frames:#?}"
    );
}

/// A config edit between the memo's observation and the baseline a prime
/// builds from it: the baseline keeps the observation's scope, so the frame
/// that tells the edit carries its `rescope`.
#[test]
fn a_config_edit_while_priming_is_told_with_its_rescope() {
    let mut world = World::new(false);
    world.fresh_ring();
    std::fs::create_dir_all(world.root.0.join("meridian")).unwrap();
    let (announce, announced) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    *world.ring.pause_after_memo_observation.lock().unwrap() = Some((announce, resumed));
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let (ring, root, registry) = (&world.ring, &world.root, &world.registry);
    std::thread::scope(|scope| {
        let prime = scope.spawn(|| ring.prime(root, registry).map(|_| ()));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::write(root.0.join(config), DOMAIN_CONFIG).unwrap();
        resume.send(()).unwrap();
        prime.join().unwrap().unwrap();
    });
    ring.cycle_now(root, registry).unwrap();

    let frames = ring.frames_after(0);
    assert_eq!(frames.len(), 1, "{frames:#?}");
    let rescope = frames[0].rescope.as_ref().expect("the edit's rescope");
    assert_eq!((rescope.cause.0.as_str(), rescope.unattested), (config, 2));
}

/// Commit `a.md` through an opened run bracket.
fn commit_run(world: &World, sink: &crate::delta_sink::RingSink<'_>, opened: &model::MerkleRoot) {
    use run::executor::{CommitFacts, DeltaSink as _};
    let before = fs::load(&world.root, Path::new("a.md")).unwrap();
    std::fs::write(world.root.0.join("a.md"), body("a.md", 1)).unwrap();
    let after = fs::load(&world.root, Path::new("a.md")).unwrap();
    sink.committed(
        &world.root,
        &CommitFacts {
            page: "a.md",
            before: &before,
            after: &after,
            receipt_path: None,
            receipt_before: None,
            root_before: opened,
            actor: "run:t1",
            now: None,
            fields: &BTreeMap::default(),
        },
    );
}

/// The run plane's bracket ([`crate::delta_sink::RingSink`]) under the same
/// law: a change absorbed between its opening and its commit is not in the
/// run frame's `root_after`.
#[test]
fn a_change_absorbed_inside_a_run_bracket_is_told_after_the_commit() {
    use run::executor::DeltaSink as _;
    let world = World::new(false);
    let ring = world.registry.ring(&world.root.0);
    let _sub = ring.subscribe();
    let (start, _) = ring.prime(&world.root, &world.registry).unwrap();
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    let opened = sink.opening(&world.root, &["a.md"]).unwrap();
    assert_eq!(opened.0, start.0);
    world.land_and_absorb(MidDoor {
        rel: "notes/b.md",
        bytes: Some("# Edited behind the engine\n"),
        absorb: Absorb::Feed,
    });
    commit_run(&world, &sink, &opened);
    drop(flock);
    ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(
        told_on(&ring),
        [
            (Some("run:t1".to_owned()), vec!["a.md".to_owned()]),
            (None, vec!["notes/b.md".to_owned()]),
        ]
    );
}

/// A reader moves the memo between the bracket's observation and its settle
/// step, and the step cannot tell the change: the file is mid-rewrite. The
/// change takes its number ahead of the run's frame, no subscriber is served
/// either until the detector tells it, and both are told once, in order.
#[test]
fn a_change_the_run_bracket_could_not_settle_is_told_by_the_detector() {
    use run::executor::DeltaSink as _;
    const LANDED: &str = "# Edited behind the engine\n";
    let world = World::new(false);
    let ring = world.registry.ring(&world.root.0);
    let _sub = ring.subscribe();
    let (start, _) = ring.prime(&world.root, &world.registry).unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let late = world.root.0.join("notes/b.md");
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    let (announced, resume) = ring.pause_next_door_observation();
    let (opened, reader_saw) = std::thread::scope(|scope| {
        let (registry, root, cache, late) = (&world.registry, &world.root, &cache, &late);
        let reader = scope.spawn(move || {
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::write(late, LANDED).unwrap();
            let saw = observe(registry, root, cache);
            std::fs::write(late, "# Mid-rewrite\n").unwrap();
            resume.send(()).unwrap();
            saw
        });
        let opened = sink.opening(&world.root, &["a.md"]).unwrap();
        (opened, reader.join().unwrap())
    });
    assert_eq!(
        opened.0, reader_saw.0,
        "the bracket starts at the settled head"
    );
    assert!(told_on(&ring).is_empty(), "the settle step held");
    std::fs::write(&late, LANDED).unwrap();
    commit_run(&world, &sink, &opened);
    drop(flock);
    assert!(told_on(&ring).is_empty(), "the run waits for its turn");
    ring.cycle_now(&world.root, &world.registry).unwrap();

    assert_eq!(
        told_on(&ring),
        [
            (None, vec!["notes/b.md".to_owned()]),
            (Some("run:t1".to_owned()), vec!["a.md".to_owned()]),
        ]
    );
    let frames = ring.frames_after(0);
    assert_eq!(frames[0].delta.root_before, start);
    assert_eq!(frames[0].delta.root_after, reader_saw);
    assert_eq!(frames[1].delta.root_before, reader_saw);
    let disk = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
    assert_eq!(frames[1].delta.root_after, disk);
}

/// The run plane's sink with a step between the executor's rename and the
/// commit's overlay.
struct BeforeOverlay<'a> {
    sink: &'a crate::delta_sink::RingSink<'a>,
    step: &'a dyn Fn(),
}

impl std::fmt::Debug for BeforeOverlay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.sink.fmt(f)
    }
}

impl run::executor::DeltaSink for BeforeOverlay<'_> {
    fn prepare(&self, root: &fs::WorkspaceRoot) -> std::io::Result<()> {
        self.sink.prepare(root)
    }

    fn opening(
        &self,
        root: &fs::WorkspaceRoot,
        files: &[&str],
    ) -> std::io::Result<model::MerkleRoot> {
        self.sink.opening(root, files)
    }

    fn committed(&self, root: &fs::WorkspaceRoot, facts: &run::executor::CommitFacts<'_>) {
        (self.step)();
        self.sink.committed(root, facts);
    }
}

/// One run commit to `page` through the executor, with `step` between its
/// rename and its overlay.
fn run_commit(world: &World, page: &str, step: &dyn Fn()) {
    use effects::{ArgValue, Effect, EffectKind, Provenance};
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let observed = fs::domain_snapshot(&world.root).unwrap().1;
    let effect = Effect {
        kind: EffectKind::SetField,
        rule_id: "t".to_owned(),
        seq: 0,
        depth: 0,
        provenance: Provenance::Run {
            invocation_id: "inv-1".to_owned(),
            root_at_eval: observed.0.clone(),
        },
        args: [("field", "status"), ("value", "done")]
            .map(|(key, value)| (key.to_owned(), ArgValue::Str(value.to_owned())))
            .into(),
    };
    run::executor::apply(
        &world.root,
        &run::executor::ApplyRequest {
            page,
            task: "t1",
            task_rev: "b3:proc",
            invocation_id: "inv-1",
            now: None,
            effects: &[effect],
            authority: &run::caps::Authority::granted(run::caps::CapSet::parse("md.edit").unwrap()),
            observed_root: &observed,
            receipt: None,
            exec: None,
            actor: None,
            depth: 0,
            delta: Some(&BeforeOverlay { sink: &sink, step }),
            fields: &BTreeMap::default(),
            birth_door: None,
            ambient: None,
        },
    )
    .unwrap();
}

/// Another process writes the file a run committed, and a reader absorbs that
/// write, before the commit overlays its own leaf (merkle-spec §6.1): the memo
/// ends on the disk's leaf, the run's frame still tells the run's own, and the
/// newer write is told in the next one.
#[test]
fn a_run_commit_leaves_no_older_leaf_over_a_newer_write() {
    let before = body("a.md", 0);
    let cases = [
        ("rewritten", Some("# Written after the run\n")),
        ("put back as it was", Some(before.as_str())),
        ("unlinked", None),
    ];
    for absorb in [Absorb::Feed, Absorb::Observation] {
        for (name, bytes) in cases {
            let world = World::new(false);
            let ring = world.registry.ring(&world.root.0);
            ring.prime(&world.root, &world.registry).unwrap();
            let cache = world.registry.domain_cache(&world.root.0);
            run_commit(&world, "a.md", &|| {
                let path = world.root.0.join("a.md");
                assert!(std::fs::read_to_string(&path).unwrap().contains("done"));
                match bytes {
                    Some(bytes) => std::fs::write(path, bytes).unwrap(),
                    None => std::fs::remove_file(path).unwrap(),
                }
                let mut memo = cache.lock().unwrap();
                if matches!(absorb, Absorb::Observation) {
                    memo.root(&world.root).unwrap();
                } else {
                    let pending = crate::feed::Pending::Paths(vec!["a.md".into()]);
                    crate::feed::apply(&world.root, &mut memo, pending);
                }
            });
            let disk = fs::domain_snapshot(&world.root).unwrap().1;
            let memo = cache.lock().unwrap().overlay_root().unwrap();
            assert_eq!(memo.0, disk.0, "{name}, {absorb:?}: the memo's root");
            ring.cycle_now(&world.root, &world.registry).unwrap();
            assert_eq!(
                told_on(&ring),
                [
                    (Some("run:t1".to_owned()), vec!["a.md".to_owned()]),
                    (None, vec!["a.md".to_owned()]),
                ],
                "{name}, {absorb:?}"
            );
        }
    }
}

/// The same for the domain config: its newer rules are not folded as a leaf,
/// so nothing is vouched until a full observation has read them.
#[test]
fn a_run_commit_of_the_config_vouches_nothing_over_newer_rules() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, "# Domain\n".to_owned()).unwrap();
    let ring = world.registry.ring(&world.root.0);
    ring.prime(&world.root, &world.registry).unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    run_commit(&world, config, &|| {
        std::fs::write(world.root.0.join(config), DOMAIN_CONFIG).unwrap();
        cache.lock().unwrap().root(&world.root).unwrap();
    });
    let mut memo = cache.lock().unwrap();
    assert!(matches!(
        memo.guard_currency(),
        fs::stable::GuardCurrency::Untrusted { .. }
    ));
    let disk = fs::domain_snapshot(&world.root).unwrap().1;
    assert_eq!(memo.root(&world.root).unwrap().0, disk.0);
}

/// Each frame's `rescope` on `ring`: cause, `unattested`, `attested`.
fn rescopes_on(ring: &WorkspaceRing) -> Vec<Option<(String, u64, u64)>> {
    ring.frames_after(0)
        .into_iter()
        .map(|frame| {
            let rescope = frame.rescope?;
            Some((rescope.cause.0, rescope.unattested, rescope.attested))
        })
        .collect()
}

/// A door whose config drops members tells it: the commit's own frame carries
/// the `rescope` with their count (wire-contract § A.9).
#[test]
fn a_door_that_narrows_the_domain_tells_its_rescope() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(
        told_on(&world.ring),
        [(Some("alice".to_owned()), vec![config.to_owned()])]
    );
    assert_eq!(
        rescopes_on(&world.ring),
        [Some((config.to_owned(), 2, 0))],
        "both drafts left"
    );
}

/// A door whose config admits files it did not read: its frame says the scope
/// moved, the frame that tells the files counts them as `attested`, and a real
/// birth beside them or after them is still named.
#[test]
fn files_a_door_admits_are_told_as_attested_and_a_birth_by_name() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    drop_the_rules(&world);
    std::fs::write(world.root.0.join("late.md"), "# Born behind the engine\n").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    std::fs::write(world.root.0.join("drafts/z.md"), "# Born later\n").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let alice = Some("alice".to_owned());
    assert_eq!(
        told_on(&world.ring),
        [
            (alice.clone(), vec![config.to_owned()]),
            (alice, vec![config.to_owned()]),
            (None, vec!["late.md".to_owned()]),
            (None, vec!["drafts/z.md".to_owned()]),
        ]
    );
    assert_eq!(
        rescopes_on(&world.ring),
        [
            Some((config.to_owned(), 2, 0)),
            Some((config.to_owned(), 0, 0)),
            Some((config.to_owned(), 0, 2)),
            None,
        ]
    );
}

/// The memo can take in one admitted file before a full observation reads the
/// rest, and a later door's settle step tells it. The rest stay admitted, not
/// born.
#[test]
fn files_a_door_admits_are_attested_however_many_frames_tell_them() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    drop_the_rules(&world);
    world.land_and_absorb(MidDoor {
        rel: "drafts/x.md",
        bytes: Some("# Edited behind the engine\n"),
        absorb: Absorb::Feed,
    });
    world.put("a.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let told = told_on(&world.ring);
    assert!(
        told.iter()
            .all(|(_, paths)| paths.iter().all(|path| !path.starts_with("drafts/"))),
        "{told:?}"
    );
    let attested: u64 = rescopes_on(&world.ring)
        .into_iter()
        .flatten()
        .map(|(_, _, attested)| attested)
        .sum();
    assert_eq!(attested, 2, "{told:?}");
}

/// Commit `text` as the domain config, `receipt` beside it, through one run
/// bracket. The files are written between its opening and its commit.
fn run_commits_config(world: &World, ring: &WorkspaceRing, text: &str, receipt: Option<&str>) {
    use run::executor::{CommitFacts, DeltaSink as _};
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    ring.prime(&world.root, &world.registry).unwrap();
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let _flock = fs::WriteLock::acquire(&world.root).unwrap();
    let opened = sink.opening(&world.root, &[config]).unwrap();
    let before = fs::load(&world.root, Path::new(config)).unwrap();
    std::fs::write(world.root.0.join(config), text).unwrap();
    if let Some(receipt) = receipt {
        std::fs::write(world.root.0.join(receipt), "# Receipt\n").unwrap();
    }
    let after = fs::load(&world.root, Path::new(config)).unwrap();
    sink.committed(
        &world.root,
        &CommitFacts {
            page: config,
            before: &before,
            after: &after,
            receipt_path: receipt,
            receipt_before: None,
            root_before: &opened,
            actor: "run:t1",
            now: None,
            fields: &BTreeMap::default(),
        },
    );
}

/// A run that commits the domain config folds it, and the receipt beside it,
/// under the rules it wrote.
#[test]
fn a_run_that_commits_the_config_folds_under_its_rules() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, "# Domain\n".to_owned()).unwrap();
    let ring = world.registry.ring(&world.root.0);
    run_commits_config(&world, &ring, DOMAIN_CONFIG, Some("drafts/receipt.md"));

    let frames = ring.frames_after(0);
    assert_eq!(frames.len(), 1, "{frames:#?}");
    let disk = fs::domain_snapshot(&world.root).unwrap().1;
    assert_eq!(frames[0].delta.root_after.0, disk.0);
    assert_eq!(rescopes_on(&ring), [Some((config.to_owned(), 2, 0))]);
}

/// A run whose config moves the rules and no leaf tells it, and the next
/// outside birth is told by name.
#[test]
fn a_run_that_moves_the_rules_alone_tells_its_rescope() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    let ignores_itself = "---\nignore:\n  - \"meridian/**\"\n---\n# Domain\n";
    world.create(config, ignores_itself.to_owned()).unwrap();
    let ring = world.registry.ring(&world.root.0);
    let more = "---\nignore:\n  - \"meridian/**\"\n  - \"nowhere/**\"\n---\n# Domain\n";
    run_commits_config(&world, &ring, more, None);
    std::fs::write(world.root.0.join("late.md"), "# Born behind the engine\n").unwrap();
    ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(
        told_on(&ring),
        [
            (Some("run:t1".to_owned()), vec![config.to_owned()]),
            (None, vec!["late.md".to_owned()]),
        ]
    );
    assert_eq!(rescopes_on(&ring), [Some((config.to_owned(), 0, 0)), None]);
}

/// A door whose settle step is held (a file mid-rewrite) widens the domain,
/// and the next door's settle step tells the change with the new scope before
/// anything read the admitted files. They are still admitted, not born.
#[test]
fn files_admitted_past_a_held_baseline_are_attested() {
    const LANDED: &str = "# Edited behind the engine\n";
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    let rel = "notes/b.md";
    world.land_and_absorb(MidDoor {
        rel,
        bytes: Some(LANDED),
        absorb: Absorb::Feed,
    });
    std::fs::write(world.root.0.join(rel), "# Mid-rewrite\n").unwrap();
    drop_the_rules(&world);
    std::fs::write(world.root.0.join(rel), LANDED).unwrap();
    world.put("a.md").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();

    let told = told_on(&world.ring);
    assert!(
        told.iter()
            .all(|(_, paths)| paths.iter().all(|path| !path.starts_with("drafts/"))),
        "{told:?}"
    );
    let rescopes = rescopes_on(&world.ring);
    let attested: u64 = rescopes.iter().flatten().map(|rescope| rescope.2).sum();
    assert_eq!(attested, 2, "{told:?} {rescopes:?}");
}

/// The config a door removes is the `cause` of the frame that counts the files
/// its rules kept out: the scope in effect then has no config.
#[test]
fn files_admitted_by_a_removed_config_name_it_as_the_cause() {
    let config = fs::domain::DOMAIN_CONFIG_PATH;
    let mut world = World::new(false);
    world.create(config, DOMAIN_CONFIG.to_owned()).unwrap();
    world.remove(config).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(
        rescopes_on(&world.ring),
        [
            Some((config.to_owned(), 2, 0)),
            Some((config.to_owned(), 0, 0)),
            Some((config.to_owned(), 0, 2)),
        ]
    );
    assert_eq!(told_on(&world.ring)[2], (None, vec![]));
}

/// A detect cycle that takes a scope no leaf moved with has read the disk: a
/// path the old rules kept out is a birth right after it.
#[test]
fn a_birth_after_a_scope_that_moved_alone_is_told_by_name() {
    let mut world = World::new(false);
    // A cycle that runs out of it has not proven its read, and the birth is
    // then told as a count.
    world.set_probe_budget(Duration::from_secs(60));
    std::fs::remove_dir_all(world.root.0.join("drafts")).unwrap();
    let config = world.root.0.join(fs::domain::CONFIG_FILE_NAME);
    std::fs::write(&config, "ignore:\n  - \"drafts/**\"\n").unwrap();
    let cache = world.registry.domain_cache(&world.root.0);
    cache.lock().unwrap().root(&world.root).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    std::fs::remove_file(&config).unwrap();
    cache.lock().unwrap().root(&world.root).unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let seen = world.ring.frames_after(0).len();
    std::fs::create_dir(world.root.0.join("drafts")).unwrap();
    std::fs::write(world.root.0.join("drafts/new.md"), "# Born\n").unwrap();
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    assert_eq!(
        told_on(&world.ring)[seen..],
        [(None, vec!["drafts/new.md".to_owned()])]
    );
    assert_eq!(rescopes_on(&world.ring)[seen..], [None]);
}

/// Cost-shape gate for O(moved) `WorkspaceRing::settle`: after a 1-file
/// outside edit on a 200-file corpus, a door's settle must touch O(1) leaves
/// (never enumerating all 200 leaves) and produce the exact same frames and
/// baseline root as the whole-view path.
#[test]
fn settle_after_single_outside_edit_does_not_enumerate_corpus() {
    const CORPUS_FILES: usize = 200;

    fn run_case(force_whole: bool) -> (usize, Vec<DeltaFrame>, Option<Root>) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for i in 0..CORPUS_FILES {
            std::fs::write(
                ws.join(format!("p{i:03}.md")),
                format!("# Page {i}\n\n- item v0 ^t1\n"),
            )
            .unwrap();
        }
        let mut config = crate::Config::for_cache_root(dir.path().join("cache"));
        config.socket_path = dir.path().join("daemon.sock");
        config.state_path = dir.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        let root = fs::WorkspaceRoot(std::fs::canonicalize(ws).unwrap());
        let ring = WorkspaceRing::new(&root);
        ring.follow_whole.store(force_whole, Ordering::SeqCst);
        ring.prime(&root, &registry).unwrap();

        // One outside edit, absorbed into the resident memo (so memo head moves
        // past watch.root).
        let edited = b"# Page 0\n\n- item v1 ^t1\n";
        std::fs::write(root.0.join("p000.md"), edited).unwrap();
        let cache = registry.domain_cache(&root.0);
        {
            let mut memo = cache.lock().unwrap();
            memo.absorb_leaf(Path::new("p000.md"), model::leaf_digest(edited))
                .unwrap();
        }

        // Write door calls WorkspaceRing::settle under flock.
        let before = ring.settle_leaves_touched.load(Ordering::SeqCst);
        let (settled_root, _checked) = ring
            .settle(&registry, &root, &cache, None, None, &Bodies::new())
            .unwrap();
        let touched = ring.settle_leaves_touched.load(Ordering::SeqCst) - before;
        let frames = ring.frames_after(0);
        let watch_root = ring.state().watch.root().cloned();
        assert_eq!(
            watch_root.as_ref().map(|r| r.0.as_str()),
            Some(settled_root.0.as_str())
        );
        (touched, frames, watch_root)
    }

    let (touched_moved, frames_moved, root_moved) = run_case(false);
    let (touched_whole, frames_whole, root_whole) = run_case(true);

    assert_eq!(
        touched_whole, CORPUS_FILES,
        "whole-view baseline must enumerate all {CORPUS_FILES} leaves"
    );
    assert!(
        touched_moved <= 4,
        "1-file outside edit settle must not enumerate corpus ({CORPUS_FILES} leaves); touched {touched_moved}"
    );
    assert_eq!(touched_moved, 1, "expected exactly 1 leaf touched");
    assert_eq!(root_moved, root_whole);
    assert_eq!(frames_moved, frames_whole);
}

/// Equivalence gate: O(moved) `WorkspaceRing::settle` produces the exact same
/// frames and baseline state as the full diff across adds, edits, removes,
/// echo-back reverts, domain rescope, and `follow_blind` fallback.
#[test]
fn settle_moved_matches_full_diff_for_adds_edits_removes_echo_and_rescope() {
    fn run_history(
        force_whole: bool,
    ) -> (Vec<DeltaFrame>, Option<Root>, Option<fs::domain::Scope>) {
        let mut world = World::new(force_whole);
        let cache = world.registry.domain_cache(&world.root.0);

        // 1. Add + edit + remove + echo-back outside edits absorbed into memo.
        let born = b"# Born\n\n- item v0 ^t1\n";
        let edited = b"# a.md\n\n- item v99 ^t1\n";
        let temp = b"# notes/b.md\n\n- temp ^t1\n";
        let orig_b = body("notes/b.md", 0);
        std::fs::write(world.root.0.join("born.md"), born).unwrap();
        std::fs::write(world.root.0.join("a.md"), edited).unwrap();
        std::fs::remove_file(world.root.0.join("notes/c.md")).unwrap();
        {
            let mut memo = cache.lock().unwrap();
            memo.absorb_leaf(Path::new("born.md"), model::leaf_digest(born))
                .unwrap();
            memo.absorb_leaf(Path::new("a.md"), model::leaf_digest(edited))
                .unwrap();
            memo.absorb_remove(Path::new("notes/c.md")).unwrap();
            // Echo-back: move notes/b.md away and back so leaf_log names it
            // with its original digest.
            memo.absorb_leaf(Path::new("notes/b.md"), model::leaf_digest(temp))
                .unwrap();
            memo.absorb_leaf(
                Path::new("notes/b.md"),
                model::leaf_digest(orig_b.as_bytes()),
            )
            .unwrap();
        }
        let _ = world
            .ring
            .settle(
                &world.registry,
                &world.root,
                &cache,
                None,
                None,
                &Bodies::new(),
            )
            .unwrap();

        // 2. Domain config narrowing (drops drafts/*) settled via door.
        let cfg_rel = fs::domain::DOMAIN_CONFIG_PATH;
        let cfg_path = world.root.0.join(cfg_rel);
        std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        std::fs::write(&cfg_path, DOMAIN_CONFIG).unwrap();
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_config(
                Path::new(cfg_rel),
                Some(model::leaf_digest(DOMAIN_CONFIG.as_bytes())),
                fs::domain::Scope::markdown(DOMAIN_CONFIG),
            )
            .unwrap();
        }
        let _ = world
            .ring
            .settle(
                &world.registry,
                &world.root,
                &cache,
                None,
                None,
                &Bodies::new(),
            )
            .unwrap();

        // 3. Door commit after settle.
        world.files.insert("a.md".to_owned(), 99);
        world.put("a.md").unwrap();

        let frames = world.ring.frames_after(0);
        let state = world.ring.state();
        (
            frames,
            state.watch.root().cloned(),
            state.watch.scope().cloned(),
        )
    }

    let (frames_moved, root_moved, scope_moved) = run_history(false);
    let (frames_whole, root_whole, scope_whole) = run_history(true);
    assert_eq!(root_moved, root_whole);
    assert_eq!(scope_moved, scope_whole);
    assert_eq!(frames_moved, frames_whole);
}

fn splice_p000_args() -> SpliceArgs {
    SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path("p000.md".to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some("alice".to_owned()),
        now: Some("2026-08-15T00:00:00Z".to_owned()),
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: vec![wire::Edit {
            target: wire::SecRef::Anchor {
                anchor: "t1".to_owned(),
            },
            edit: wire::EditShape::Match {
                old: "v0".to_owned(),
                new: "v1".to_owned(),
            },
            if_node_rev: None,
        }],
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::default(),
    }
}

/// Regression + cost-shape gate (Round 10 P2): when an outside edit overlaps a
/// door commit, `chain_root()` folds a root the memo never stood on as its
/// served root. Recording that chain root alongside its `ahead` paths keeps
/// the very next `WorkspaceRing::settle` in `O(moved)` instead of falling back
/// to a full-corpus `LeafSnapshot` diff, while matching full diff identically.
#[test]
fn settle_after_overlapped_commit_chain_root_stays_o_moved_and_matches_full_diff() {
    const CORPUS_FILES: usize = 200;

    fn run_case(force_whole: bool) -> (usize, Vec<DeltaFrame>, Option<Root>) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        for i in 0..CORPUS_FILES {
            let name = format!("p{i:03}.md");
            std::fs::write(root.0.join(&name), format!("# {name}\n\n- v0 ^t1\n")).unwrap();
        }

        let reg_dir = dir.path().join(".reg");
        std::fs::create_dir_all(&reg_dir).unwrap();
        let mut config = crate::Config::for_cache_root(reg_dir.join("cache"));
        config.socket_path = reg_dir.join("daemon.sock");
        config.state_path = reg_dir.join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();
        registry.register(&root.0);

        let ring = Arc::new(WorkspaceRing::new(&root));
        let _sub = ring.subscribe();
        let _ = ring.prime(&root, &registry).unwrap();
        let cache = registry.write_door_cache(&root.0);

        // 1. Real write-door splice on p000.md overlapping outside changes
        //    (edit p001.md + add born.md + remove p002.md) absorbed into the
        //    memo right after chain_head() opens the overlay journal.
        let plane = DoorPlane::new(&registry, &root, &ring, &cache);
        let observe = || {
            let head = plane.chain_head()?;
            let outside_edit = b"# p001.md\n\n- outside-edit ^t1\n";
            let outside_born = b"# born.md\n\n- outside-born ^t1\n";
            std::fs::write(root.0.join("p001.md"), outside_edit).unwrap();
            std::fs::write(root.0.join("born.md"), outside_born).unwrap();
            std::fs::remove_file(root.0.join("p002.md")).unwrap();
            let mut memo = cache.lock().unwrap();
            memo.absorb_leaf(Path::new("p001.md"), model::leaf_digest(outside_edit))
                .unwrap();
            memo.absorb_leaf(Path::new("born.md"), model::leaf_digest(outside_born))
                .unwrap();
            memo.absorb_remove(Path::new("p002.md")).unwrap();
            Ok(head)
        };
        let supplied = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        wire_serve::write::splice(
            &root,
            Some(&plane),
            &splice_p000_args(),
            &[],
            Some(supplied),
        )
        .unwrap();

        let served_root = cache.lock().unwrap().overlay_root().unwrap();
        let watch_after_commit = ring.state().watch.root().cloned().unwrap();
        assert_ne!(
            watch_after_commit.0, served_root.0,
            "overlapped commit must leave watch root on chain_root distinct from overlay_root"
        );

        // 2. One more outside edit lands after the commit, before the next settle.
        let later_edit = b"# p003.md\n\n- later-outside ^t1\n";
        std::fs::write(root.0.join("p003.md"), later_edit).unwrap();
        {
            let mut memo = cache.lock().unwrap();
            memo.absorb_leaf(Path::new("p003.md"), model::leaf_digest(later_edit))
                .unwrap();
        }

        // 3. Next write door runs settle: must classify all 4 movers in O(moved)
        //    (compare against force_whole from the exact same chain_root watch state).
        ring.follow_whole.store(force_whole, Ordering::SeqCst);
        let before = ring.settle_leaves_touched.load(Ordering::SeqCst);
        let (settled_root, _checked) = ring
            .settle(&registry, &root, &cache, None, None, &Bodies::new())
            .unwrap();
        let touched = ring.settle_leaves_touched.load(Ordering::SeqCst) - before;
        let frames = ring.frames_after(0);
        let watch_root = ring.state().watch.root().cloned();
        assert_eq!(
            watch_root.as_ref().map(|r| r.0.as_str()),
            Some(settled_root.0.as_str())
        );
        (touched, frames, watch_root)
    }

    let (touched_moved, frames_moved, root_moved) = run_case(false);
    let (touched_whole, frames_whole, root_whole) = run_case(true);

    assert_eq!(
        touched_whole, CORPUS_FILES,
        "whole-view baseline must enumerate all {CORPUS_FILES} leaves"
    );
    assert_eq!(
        touched_moved, 4,
        "settle after overlapped chain_root must touch only the 3 ahead + 1 later movers, not {CORPUS_FILES}; touched {touched_moved}"
    );
    assert_eq!(root_moved, root_whole);
    assert_eq!(frames_moved, frames_whole);
}
