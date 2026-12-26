//! Recovery and lifecycle gates for the disposable document cache.
use super::*;
use std::fs as disk;

#[test]
fn server_shutdown_flushes_the_latest_world_and_restart_parses_zero() {
    fn config(base: &Path) -> crate::Config {
        let mut config = crate::Config::for_cache_root(base.join("cache"));
        config.socket_path = base.join("server.sock");
        config.drain_cold_builds = Duration::from_secs(30);
        config
    }
    let fixture = crate::test_support::TestServer::start(config).unwrap();
    let ws = fixture.path().join("ws");
    disk::create_dir_all(&ws).unwrap();
    disk::write(ws.join("a.md"), "# First\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    fixture.with(|server| {
        server.registry().register(&ws);
        server.registry().warm_or_build(&ws).unwrap();
        server.registry().save_checkpoints();
    });
    let cache = fixture.path().join("cache");
    let file = crate::parsed_cache::path(&cache, &ws);
    let started = Instant::now();
    while !file.is_file() && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(file.is_file(), "first baseline saved");
    disk::write(ws.join("a.md"), "# Latest\n").unwrap();
    fixture.with(|server| {
        server.registry().warm_or_build(&ws).unwrap();
    });
    fixture.stop(); // retain the fixture tree across a real server stop
    fixture.ensure_live(config).unwrap();
    fixture.with(|server| {
        assert_eq!(
            server.registry().warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 0 }
        );
        assert_eq!(
            server
                .registry()
                .engine_snapshot(&ws)
                .unwrap()
                .eager_docs()
                .unwrap()["a.md"]
                .raw
                .as_str(),
            "# Latest\n"
        );
    });
}

#[test]
fn corrupt_snapshot_is_healed_even_after_an_earlier_save_in_this_process() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    let file = crate::parsed_cache::path(&reg.cache_root, &ws);
    disk::write(&file, b"corrupt header").unwrap();
    reg.reap_to_budget(1);
    assert_eq!(
        reg.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 }
    );
    reg.save_pending_parsed();
    assert_ne!(disk::read(&file).unwrap(), b"corrupt header");
    reg.reap_to_budget(1);
    assert_eq!(
        reg.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 }
    );
}

#[test]
fn restored_builder_cannot_regress_a_newer_concurrent_publication() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    drop(reg);
    let restarted = Arc::new(registry(home.path()));
    restarted.register(&ws);
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *restarted.pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));
    let a = Arc::clone(&restarted);
    let a_ws = ws.clone();
    let first = std::thread::spawn(move || a.warm_or_build(&a_ws).unwrap());
    arrived_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("restored builder reached publication");
    disk::write(ws.join("a.md"), "# Newer publication\n").unwrap();
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 1 }
    );
    let newer = restarted
        .engine_snapshot(&ws)
        .unwrap()
        .at_fingerprint
        .clone();
    release_tx.send(()).unwrap();
    first.join().unwrap();
    let final_engine = restarted.engine_snapshot(&ws).unwrap();
    assert_eq!(final_engine.at_fingerprint, newer);
    assert_eq!(
        final_engine.eager_docs().unwrap()["a.md"].raw.as_str(),
        "# Newer publication\n"
    );
}

fn fixture(home: &Path) -> (Registry, PathBuf) {
    let ws = home.join("ws");
    disk::create_dir_all(&ws).unwrap();
    disk::write(ws.join("a.md"), "# A\n").unwrap();
    disk::write(ws.join("b.md"), "# B\n").unwrap();
    disk::write(ws.join("bad.md"), [0xff]).unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    let reg = registry(home);
    reg.register(&ws);
    assert_eq!(
        reg.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 }
    );
    (reg, ws)
}

fn registry(home: &Path) -> Registry {
    let cache = home.join("cache");
    disk::create_dir_all(&cache).unwrap();
    Registry::new(StateStore::new(home.join("state.json")), cache, Vec::new())
}

#[test]
fn unchanged_restart_parses_zero_and_retains_invalid_utf8() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_pending_parsed();
    let original = reg.engine_snapshot(&ws).unwrap();
    drop(reg);
    let restarted = registry(home.path());
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 }
    );
    let restored = restarted.engine_snapshot(&ws).unwrap();
    assert_eq!(restored.at_fingerprint, original.at_fingerprint);
    assert_eq!(restored.unserved, original.unserved);
    assert_eq!(restored.leaves, original.leaves);
    for (path, doc) in original.eager_docs().unwrap() {
        assert_eq!(restored.eager_docs().unwrap()[path].root, doc.root);
    }
}

#[test]
fn older_snapshot_reconciles_one_mover_and_a_rename() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_pending_parsed();
    drop(reg);
    disk::write(ws.join("a.md"), "# Changed\n").unwrap();
    disk::rename(ws.join("b.md"), ws.join("renamed.md")).unwrap();
    let restarted = registry(home.path());
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 1 }
    );
    let engine = restarted.engine_snapshot(&ws).unwrap();
    assert!(!engine.eager_docs().unwrap().contains_key("b.md"));
    assert_eq!(
        engine.eager_docs().unwrap()["renamed.md"].raw.as_str(),
        "# B\n"
    );
    assert_eq!(
        engine.at_fingerprint,
        fs::domain_snapshot(&fs::WorkspaceRoot(ws)).unwrap().1
    );
}

#[test]
fn deletion_addition_and_invalid_utf8_repair_match_fresh_truth() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    drop(reg);
    disk::remove_file(ws.join("a.md")).unwrap();
    disk::write(ws.join("new.md"), "# New\n").unwrap();
    disk::write(ws.join("bad.md"), "# Repaired\n").unwrap();
    let restarted = registry(home.path());
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 }
    );
    let engine = restarted.engine_snapshot(&ws).unwrap();
    assert!(!engine.eager_docs().unwrap().contains_key("a.md"));
    assert!(engine.unserved.is_empty());
    assert_eq!(
        engine.at_fingerprint,
        fs::domain_snapshot(&fs::WorkspaceRoot(ws)).unwrap().1
    );
}

#[test]
fn budget_eviction_preserves_a_zero_parse_rewarm() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    assert_eq!(reg.reap_to_budget(1), vec![ws.clone()]);
    assert!(reg.engine_snapshot(&ws).is_none());
    assert!(crate::parsed_cache::path(&reg.cache_root, &ws).is_file());
    assert_eq!(
        reg.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 }
    );
}

#[test]
fn a_busy_saver_neither_prevents_eviction_nor_pins_queued_engines() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    let engine = reg.engine_snapshot(&ws).unwrap();
    let weak = Arc::downgrade(&engine);
    drop(engine);
    let gate = reg.persistence_gate.lock().unwrap();
    assert_eq!(reg.reap_to_budget(1), vec![ws.clone()]);
    assert!(
        weak.upgrade().is_none(),
        "queued path must not retain the engine"
    );
    drop(gate);
    reg.save_pending_parsed();
    assert!(
        reg.engine_snapshot(&ws).is_none(),
        "save must never warm a victim"
    );
}

#[test]
fn a_held_memo_does_not_park_the_saver_or_corpus_lookup() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    let memo = reg.domain_cache(&ws);
    let _held = memo.lock().unwrap();
    assert!(!reg.persist_workspace(&ws, true), "memo was skipped");
    assert!(reg.engine_snapshot(&ws).is_some());
    assert!(crate::parsed_cache::path(&reg.cache_root, &ws).is_file());
}

#[test]
fn failed_cache_storage_preserves_service_and_eviction() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    let dir = cache::parsed_drawer_dir(&reg.cache_root, &ws);
    disk::create_dir_all(dir.parent().unwrap()).unwrap();
    disk::write(&dir, "a file blocks the cache directory").unwrap();
    assert!(!reg.persist_workspace(&ws, true));
    assert_eq!(reg.warm_or_build(&ws).unwrap(), WarmOutcome::Reused);
    assert_eq!(reg.reap_to_budget(1), vec![ws.clone()]);
    assert_eq!(
        reg.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 }
    );
}

#[test]
fn unrelated_sql_drawer_loss_does_not_discard_parsed_documents() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    cache::remove_drawer(&cache::drawer_dir(&reg.cache_root, &ws)).unwrap();
    drop(reg);
    let restarted = registry(home.path());
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 }
    );
}

#[test]
fn unregister_discards_the_snapshot_and_pending_save() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    assert!(reg.unregister(&ws));
    reg.save_pending_parsed();
    assert!(!crate::parsed_cache::path(&reg.cache_root, &ws).exists());
    assert!(!crate::checkpoint::path(&reg.cache_root, &ws).exists());
}

#[test]
fn periodic_observation_saves_do_not_rewrite_the_parsed_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_checkpoints();
    let file = crate::parsed_cache::path(&reg.cache_root, &ws);
    let before = disk::read(&file).unwrap();
    disk::write(ws.join("a.md"), "# Changed\n").unwrap();
    reg.warm_or_build(&ws).unwrap();
    reg.save_observation_checkpoints();
    assert_eq!(disk::read(&file).unwrap(), before);
    reg.save_checkpoints();
    assert_ne!(disk::read(&file).unwrap(), before);
}

#[test]
fn periodic_observation_saves_stamp_and_heal_the_storage_drawer() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    let dir = cache::drawer_dir(&reg.cache_root, &ws);
    let sentinel = dir.join("registered.json");
    let probe_last_use = || match cache::probe(&dir) {
        cache::Probe::Hit(s) => Some(s.last_use),
        cache::Probe::Miss => None,
    };

    // A last use from long ago is refreshed: the storage drawer of a resident
    // workspace must never age out.
    let cache::Probe::Hit(mut old) = cache::probe(&dir) else {
        panic!("registration wrote the storage drawer's sentinel");
    };
    old.last_use = 1;
    disk::write(&sentinel, serde_json::to_vec(&old).unwrap()).unwrap();
    reg.save_observation_checkpoints();
    assert!(probe_last_use().unwrap() > 1, "last use refreshed");

    // A segment with no sentinel (adopted from the state file after a version
    // bump) gets one, so the sweeps can see it.
    disk::remove_file(&sentinel).unwrap();
    reg.save_observation_checkpoints();
    assert!(probe_last_use().is_some(), "sentinel healed");
}

#[test]
fn restore_skips_last_use_stamp_while_the_drawer_is_busy() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_pending_parsed();
    drop(reg);

    let restarted = Arc::new(registry(home.path()));
    restarted.register(&ws);
    let dir = cache::parsed_drawer_dir(&restarted.cache_root, &ws);
    let held = cache::DrawerLock::acquire(&dir).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = Arc::clone(&restarted);
    let worker_ws = ws.clone();
    let thread = std::thread::spawn(move || {
        let result = worker.warm_or_build(&worker_ws);
        done_tx.send(result).unwrap();
    });
    let outcome = done_rx.recv_timeout(Duration::from_secs(5));
    drop(held);
    thread.join().unwrap();
    let outcome = outcome
        .expect("restore must not wait for the optional last-use stamp")
        .unwrap();
    assert_eq!(outcome, WarmOutcome::Built { docs: 0 });
}

#[test]
fn running_server_shutdown_completes_with_a_busy_parsed_drawer() {
    let config = |base: &Path| {
        let mut config = crate::Config::for_cache_root(base.join("cache"));
        config.socket_path = base.join("server.sock");
        config.drain_cold_builds = Duration::from_secs(30);
        config
    };
    let fixture = crate::test_support::TestServer::start(config).unwrap();
    let ws = fixture.path().join("ws");
    disk::create_dir_all(&ws).unwrap();
    disk::write(ws.join("a.md"), "# A\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    fixture.with(|server| {
        server.registry().register(&ws);
        server.registry().warm_or_build(&ws).unwrap();
        server.registry().save_pending_parsed();
        let old_fingerprint = server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .clone();
        disk::write(ws.join("a.md"), "# Changed before shutdown\n").unwrap();
        // The server's own pre-warm may have built it first; the fingerprint
        // below tells a built generation from a stale one.
        server.registry().warm_or_build(&ws).unwrap();
        assert_ne!(
            server
                .registry()
                .engine_snapshot(&ws)
                .unwrap()
                .at_fingerprint,
            old_fingerprint,
            "shutdown must have a dirty parsed snapshot to save"
        );
    });
    let dir = cache::parsed_drawer_dir(&fixture.path().join("cache"), &ws);
    let held = cache::DrawerLock::acquire(&dir).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let shutdown = std::thread::spawn(move || {
        fixture.shutdown();
        done_tx.send(()).unwrap();
    });
    let completion = done_rx.recv_timeout(Duration::from_secs(5));
    drop(held);
    shutdown.join().unwrap();
    completion.expect("server shutdown must not wait for the optional parsed-cache save");
}

#[test]
fn observation_checkpoint_stamping_skips_a_busy_parsed_drawer() {
    let home = tempfile::tempdir().unwrap();
    let (reg, ws) = fixture(home.path());
    reg.save_pending_parsed();
    let reg = Arc::new(reg);
    let dir = cache::parsed_drawer_dir(&reg.cache_root, &ws);
    let held = cache::DrawerLock::acquire(&dir).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = Arc::clone(&reg);
    let observation = std::thread::spawn(move || {
        worker.save_observation_checkpoints();
        done_tx.send(()).unwrap();
    });
    let completion = done_rx.recv_timeout(Duration::from_secs(5));
    drop(held);
    observation.join().unwrap();
    completion.expect("observation stamping must not wait for the optional cache lock");
}

/// A registry whose generations are built through a residency host over its
/// own backing store under `home`, as each daemon start has.
fn hosted(home: &Path, backing: &str) -> Registry {
    hosted_with(home, backing).0
}

/// [`hosted`] with its host.
fn hosted_with(home: &Path, backing: &str) -> (Registry, Arc<crate::residency::Host>) {
    let host = Arc::new(crate::residency::Host::new(
        crate::residency::controller::Controller::new(2 << 30),
        crate::raw_store::RawStore::new(&home.join(backing)).unwrap(),
    ));
    let registry = registry(home).with_residency(Some(Arc::clone(&host)));
    (registry, host)
}

/// A workspace whose members carry every fact a slot records: an alias, a
/// link into another mount root, and bytes that are not UTF-8.
fn hosted_fixture(home: &Path) -> PathBuf {
    let ws = home.join("ws");
    disk::create_dir_all(&ws).unwrap();
    disk::write(ws.join("a.md"), "# A\n").unwrap();
    disk::write(
        ws.join("b.md"),
        "---\naliases: [bee]\n---\n# B\n\n[[a]] and [[other:page]]\n",
    )
    .unwrap();
    disk::write(ws.join("bad.md"), [0xff]).unwrap();
    workspace::canonicalize(&ws).unwrap()
}

/// What a generation's catalog answers without leasing a body.
fn facts(engine: &WorkspaceEngine) -> impl PartialEq + std::fmt::Debug {
    use model::catalog::DocumentCatalog as _;
    use view::walk::LockFacts as _;
    (
        engine.at_fingerprint.clone(),
        engine.leaves.clone(),
        engine.unserved.clone(),
        (*engine.index).clone(),
        engine
            .revisions()
            .map(|(path, rev)| (path.to_owned(), rev.clone()))
            .collect::<Vec<_>>(),
        engine.link_roots(),
        engine.lock_roots(),
    )
}

/// One member's leased bytes.
fn leased_raw(engine: &WorkspaceEngine, path: &str) -> String {
    use model::catalog::DocumentCatalog as _;
    let lease = engine.pin(path).unwrap().expect("a member");
    lease.document().unwrap().raw.as_str().to_owned()
}

/// Under a residency host a cold start adopts the saved snapshot into slots
/// and parses only the movers: none when nothing moved, then an edit and an
/// addition while a rename adopts its record (merkle-spec §6.9, restore
/// under a host). The adopted generation answers what the built one did.
#[test]
fn a_host_restart_adopts_the_snapshot_and_parses_only_the_movers() {
    let home = tempfile::tempdir().unwrap();
    let ws = hosted_fixture(home.path());
    let (built, host) = hosted_with(home.path(), "backing-1");
    built.register(&ws);
    assert_eq!(
        built.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 }
    );
    built.save_pending_parsed();
    assert!(
        crate::parsed_cache::path(&built.cache_root, &ws).is_file(),
        "a host-built generation saves its snapshot after a cold build"
    );
    let report = host.controller.report();
    assert_eq!(
        (report.bodies, report.reserved, report.pinned),
        (0, 0, 0),
        "the save encodes from retained backing and takes no allowance: {report:?}"
    );
    let original = built.engine_snapshot(&ws).unwrap();
    let b_raw = leased_raw(&original, "b.md");

    let restarted = hosted(home.path(), "backing-2");
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 },
        "an unchanged restart parses nothing"
    );
    let adopted = restarted.engine_snapshot(&ws).unwrap();
    assert!(adopted.eager_docs().is_none(), "its bodies are leased");
    assert_eq!(facts(&adopted), facts(&original));
    assert_eq!(leased_raw(&adopted, "b.md"), b_raw);
    drop((adopted, restarted, original, built));

    disk::write(ws.join("a.md"), "# Changed\n").unwrap();
    disk::rename(ws.join("b.md"), ws.join("renamed.md")).unwrap();
    disk::write(ws.join("new.md"), "# New\n").unwrap();
    let moved = hosted(home.path(), "backing-3");
    moved.register(&ws);
    assert_eq!(
        moved.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 2 },
        "the edit and the addition parse; the rename adopts its record"
    );
    let engine = moved.engine_snapshot(&ws).unwrap();
    assert_eq!(
        engine.at_fingerprint,
        fs::domain_snapshot(&fs::WorkspaceRoot(ws.clone()))
            .unwrap()
            .1
    );
    assert_eq!(leased_raw(&engine, "renamed.md"), b_raw);
    assert_eq!(leased_raw(&engine, "a.md"), "# Changed\n");
    assert_eq!(
        engine.index.resolve_linkpath("bee", "a.md").as_deref(),
        Some("renamed.md"),
        "the adopted member is indexed under its current path"
    );
    assert_eq!(engine.index.resolve_linkpath("b", "a.md"), None);

    // The cold start queued a save: the snapshot now holds the movers too.
    moved.save_pending_parsed();
    drop((engine, moved));
    let settled = hosted(home.path(), "backing-4");
    settled.register(&ws);
    assert_eq!(
        settled.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 0 }
    );
}

/// A host save copies the records of the snapshot it replaces and reads only
/// the members none covers (merkle-spec §6.9, saving under a host): with
/// every retained body unreadable the unchanged member's record is still in
/// the new snapshot, and the mover, whose backing could not be read, is the
/// one member the next start parses.
#[test]
fn a_host_save_carries_the_replaced_snapshots_records_without_reading_their_members() {
    let home = tempfile::tempdir().unwrap();
    let ws = hosted_fixture(home.path());
    let built = hosted(home.path(), "backing-1");
    built.register(&ws);
    built.warm_or_build(&ws).unwrap();
    built.save_pending_parsed();
    drop(built);

    disk::write(ws.join("a.md"), "# Changed\n").unwrap();
    let restarted = hosted(home.path(), "backing-2");
    restarted.register(&ws);
    assert_eq!(
        restarted.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 1 }
    );
    for store in disk::read_dir(home.path().join("backing-2")).unwrap() {
        for segment in disk::read_dir(store.unwrap().path()).unwrap() {
            disk::write(segment.unwrap().path(), []).unwrap();
        }
    }
    let file = crate::parsed_cache::path(&restarted.cache_root, &ws);
    let before = disk::read(&file).unwrap();
    restarted.save_pending_parsed();
    assert_ne!(disk::read(&file).unwrap(), before, "the save ran");
    drop(restarted);

    let next = hosted(home.path(), "backing-3");
    next.register(&ws);
    assert_eq!(
        next.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 1 },
        "b.md's record was carried; a.md was written as an abstention"
    );
}

/// Run only on an explicitly copied corpus; the marker is a custody receipt.
/// The normal test suite stays small. The caller controls OS cache conditions.
#[test]
#[ignore = "set MRD_BENCH_CORPUS to an owned corpus copy with .durable-cache-benchmark marker"]
fn durable_corpus_restore_measurement() {
    let ws = PathBuf::from(std::env::var_os("MRD_BENCH_CORPUS").expect("owned corpus copy"));
    assert!(ws.join(".durable-cache-benchmark").is_file());
    let home = tempfile::tempdir().unwrap();
    let reg = registry(home.path());
    let ws = workspace::canonicalize(&ws).unwrap();
    reg.register(&ws);
    let began = Instant::now();
    let first = reg.warm_or_build(&ws).unwrap();
    let cold = began.elapsed();
    let began = Instant::now();
    reg.save_checkpoints();
    let save = began.elapsed();
    let (fingerprint, raw_bytes) = {
        let engine = reg.engine_snapshot(&ws).unwrap();
        (
            engine.at_fingerprint.clone(),
            engine
                .eager_docs()
                .unwrap()
                .values()
                .map(|d| d.raw.len())
                .sum::<usize>(),
        )
    };
    let snapshot_bytes = disk::metadata(crate::parsed_cache::path(&reg.cache_root, &ws))
        .unwrap()
        .len();
    drop(reg);
    let restarted = registry(home.path());
    restarted.register(&ws);
    let began = Instant::now();
    let second = restarted.warm_or_build(&ws).unwrap();
    let restore = began.elapsed();
    assert_eq!(second, WarmOutcome::Built { docs: 0 });
    assert_eq!(
        restarted.engine_snapshot(&ws).unwrap().at_fingerprint,
        fingerprint
    );
    eprintln!(
        "durable-cache-bench first={first:?} restored={second:?} cold_s={:.3} save_s={:.3} restore_s={:.3}",
        cold.as_secs_f64(),
        save.as_secs_f64(),
        restore.as_secs_f64()
    );
    eprintln!(
        "durable-cache-bench raw_bytes={raw_bytes} snapshot_bytes={snapshot_bytes} fingerprint={} semantic_generation={}",
        fingerprint.0,
        parse_cache::GENERATION
    );
}

/// [`durable_corpus_restore_measurement`] under a residency host: the cold
/// build, the first save (every member parsed), the adopting restart, and a
/// save over the snapshot it adopted with one member moved.
#[test]
#[ignore = "set MRD_BENCH_CORPUS to an owned corpus copy with .durable-cache-benchmark marker"]
fn hosted_corpus_restore_measurement() {
    let ws = PathBuf::from(std::env::var_os("MRD_BENCH_CORPUS").expect("owned corpus copy"));
    assert!(ws.join(".durable-cache-benchmark").is_file());
    let home = tempfile::tempdir().unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    let reg = hosted(home.path(), "backing-1");
    reg.register(&ws);
    let began = Instant::now();
    let first = reg.warm_or_build(&ws).unwrap();
    let cold = began.elapsed();
    let began = Instant::now();
    reg.save_checkpoints();
    let save = began.elapsed();
    let fingerprint = reg.engine_snapshot(&ws).unwrap().at_fingerprint.clone();
    let file = crate::parsed_cache::path(&reg.cache_root, &ws);
    let snapshot_bytes = disk::metadata(&file).unwrap().len();
    drop(reg);

    let restarted = hosted(home.path(), "backing-2");
    restarted.register(&ws);
    let began = Instant::now();
    let second = restarted.warm_or_build(&ws).unwrap();
    let restore = began.elapsed();
    assert_eq!(second, WarmOutcome::Built { docs: 0 });
    assert_eq!(
        restarted.engine_snapshot(&ws).unwrap().at_fingerprint,
        fingerprint
    );
    let probe = ws.join("durable-cache-benchmark-mover.md");
    disk::write(&probe, "# Mover\n").unwrap();
    let third = restarted.warm_or_build(&ws).unwrap();
    assert_eq!(third, WarmOutcome::Built { docs: 1 });
    let began = Instant::now();
    restarted.save_checkpoints();
    let resave = began.elapsed();
    disk::remove_file(&probe).unwrap();
    eprintln!(
        "hosted-cache-bench first={first:?} restored={second:?} mover={third:?} cold_s={:.3} save_s={:.3} restore_s={:.3} resave_s={:.3}",
        cold.as_secs_f64(),
        save.as_secs_f64(),
        restore.as_secs_f64(),
        resave.as_secs_f64()
    );
    eprintln!(
        "hosted-cache-bench snapshot_bytes={snapshot_bytes} fingerprint={} semantic_generation={}",
        fingerprint.0,
        parse_cache::GENERATION
    );
}

#[test]
fn parallel_adopt_matches_serial_on_duplicates_unserved_and_corrupt_record() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cache_root = dir.path().join("cache");
    disk::create_dir_all(&ws).unwrap();
    disk::create_dir_all(&cache_root).unwrap();

    // 40 distinct docs + 2 duplicate-content paths + 1 invalid UTF-8 file.
    for i in 0..40 {
        let p = ws.join(format!("notes/doc-{i:03}.md"));
        disk::create_dir_all(p.parent().unwrap()).unwrap();
        disk::write(
            &p,
            format!(
                "---\naliases: [alias-{}, common]\n---\n# Doc {i}\nBody {i}\n",
                i % 4
            ),
        )
        .unwrap();
    }
    let dup = "---\naliases: [dup-a]\n---\n# Shared body\n";
    disk::write(ws.join("notes/dup-1.md"), dup).unwrap();
    disk::write(ws.join("notes/dup-2.md"), dup).unwrap();
    disk::write(ws.join("notes/bad-utf8.md"), b"\xff\xfe\xfd").unwrap();

    let ws = workspace::canonicalize(&ws).unwrap();

    // Seed snapshot with a hosted registry.
    let reg1 = hosted(dir.path(), "backing-1");
    reg1.register(&ws);
    let first = reg1.warm_or_build(&ws).unwrap();
    assert_eq!(first, WarmOutcome::Built { docs: 42 });
    reg1.save_checkpoints();
    let expected_fp = reg1.engine_snapshot(&ws).unwrap().at_fingerprint.clone();
    let expected_index = Arc::clone(&reg1.engine_snapshot(&ws).unwrap().index);
    let snap_path = crate::parsed_cache::path(&reg1.cache_root, &ws);
    drop(reg1);

    // Clean restart under a fresh host adopts all 42 docs with 0 parses and identical index.
    let reg2 = hosted(dir.path(), "backing-2");
    reg2.register(&ws);
    let second = reg2.warm_or_build(&ws).unwrap();
    assert_eq!(second, WarmOutcome::Built { docs: 0 });
    let eng2 = reg2.engine_snapshot(&ws).unwrap();
    assert_eq!(eng2.at_fingerprint, expected_fp);
    assert_eq!(eng2.index, expected_index);
    assert!(eng2.unserved.contains_key("notes/bad-utf8.md"));
    // PR #739 R1 P2: duplicate-content paths must each own a distinct Arc<Slot>
    // so GenerationMap::heap_bytes_isolated never sees intra-map sharing.
    let prior_slots = eng2.resident_prior().expect("hosted engine has slots").docs;
    assert!(
        !Arc::ptr_eq(
            prior_slots.get("notes/dup-1.md").expect("dup-1 slot"),
            prior_slots.get("notes/dup-2.md").expect("dup-2 slot"),
        ),
        "duplicate-content paths must hold distinct Arc<Slot> instances"
    );
    drop(reg2);

    // Corrupt a byte inside the snapshot payload: parallel adopt marks incomplete
    // and falls back to parsing only the damaged document(s), still producing
    // the exact same fingerprint and index.
    let mut bytes = disk::read(&snap_path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    disk::write(&snap_path, &bytes).unwrap();

    let reg3 = hosted(dir.path(), "backing-3");
    reg3.register(&ws);
    let third = reg3.warm_or_build(&ws).unwrap();
    let WarmOutcome::Built { docs } = third else {
        panic!("expected Built after corrupt snapshot, got {third:?}");
    };
    assert!(
        (1..42).contains(&docs),
        "expected partial adopt + fallback parse, got docs={docs}"
    );
    let eng3 = reg3.engine_snapshot(&ws).unwrap();
    assert_eq!(eng3.at_fingerprint, expected_fp);
    assert_eq!(eng3.index, expected_index);
}

#[test]
fn adopt_propagates_caller_cancellation_and_closed_store_without_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    disk::create_dir_all(&ws).unwrap();
    for i in 0..8 {
        disk::write(ws.join(format!("p{i}.md")), format!("# Page {i}\n")).unwrap();
    }
    let ws = workspace::canonicalize(&ws).unwrap();

    let reg1 = hosted(dir.path(), "backing-cancel-1");
    reg1.register(&ws);
    assert_eq!(
        reg1.warm_or_build(&ws).unwrap(),
        WarmOutcome::Built { docs: 8 }
    );
    reg1.save_checkpoints();
    let leaves = reg1.engine_snapshot(&ws).unwrap().leaves.clone();
    let cache_root = reg1.cache_root.clone();
    drop(reg1);

    // Caller cancellation propagates as ConnectionAborted instead of Ok(None).
    let reg2 = hosted(dir.path(), "backing-cancel-2");
    let host2 = reg2.residency.as_ref().expect("hosted").clone();
    let gone = fs::caller::watch(|| Some(fs::caller::Gone::Left));
    let cancel_err = crate::parsed_cache::adopt(&cache_root, &ws, &leaves, &host2)
        .expect_err("caller cancellation must propagate out of adopt");
    assert_eq!(cancel_err.kind(), io::ErrorKind::ConnectionAborted);
    drop(gone);

    // Closed RawStore propagates as Interrupted instead of Ok(None).
    host2.store.abort();
    let closed_err = crate::parsed_cache::adopt(&cache_root, &ws, &leaves, &host2)
        .expect_err("closed RawStore must propagate out of adopt");
    assert_eq!(closed_err.kind(), io::ErrorKind::Interrupted);
}
