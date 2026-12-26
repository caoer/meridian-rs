//! A commit through the settle race: a reader observes a late rewrite
//! between a write door's chain-head read and its settle step. Wire write
//! doors (`splice`, `splice_set`, `create`) take `root_before` from the
//! settled chain head, so their frame chains cleanly onto the settle frame.

use super::*;
use crate::ring::observe;
use serde_json::json;

/// A frame as `(root_before, root_after, sorted paths)`, roots by name.
type Told = (String, String, Vec<String>);

const PLAN: &str = "# Goals\n\nship by August\n";

fn setup() -> (tempfile::TempDir, fs::WorkspaceRoot, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("plan.md"), PLAN).unwrap();
    std::fs::write(root.join("notes.md"), "# Notes\n\nship by August\n").unwrap();
    std::fs::write(root.join("other.md"), "# Other\n").unwrap();
    std::fs::write(root.join("late.md"), "# Late\n").unwrap();
    let mut config = Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = in_process_registry(&config).unwrap();
    let root = fs::WorkspaceRoot(std::fs::canonicalize(root).unwrap());
    registry.register(&root.0);
    (dir, root, registry)
}

fn edit(path: &str) -> Value {
    json!({"path": path, "edits": [{
        "target": {"hpath": [{"h": if path == "plan.md" { "Goals" } else { "Notes" }}]},
        "edit": {"match": {"old": "ship by August", "new": "ship by September"}},
    }]})
}

/// Run `op` through the door with a reader's observation of a late rewrite
/// parked between the door's observation and its settle step (an edit to
/// `other.md` pending at entry when `pending`), then one detect cycle. The
/// frames, roots named: START the baseline, PRE the door's observation, MID
/// the reader's, FIN the disk at the end.
fn race(op: &Value, pending: bool) -> Vec<Told> {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _sub = ring.subscribe();
    let (start, _) = ring.prime(&root, &registry).unwrap();
    let cache = registry.domain_cache(&root.0);
    let mut pre = start.clone();
    if pending {
        std::fs::write(root.0.join("other.md"), "# Other, edited before the door\n").unwrap();
        pre = observe(&registry, &root, &cache);
    }
    let (announced, resume) = ring.pause_next_door_observation();
    let op = wire_serve::decode::decode(op.as_object().unwrap(), Rev::V3).unwrap();
    let mid = thread::scope(|scope| {
        let door = scope
            .spawn(|| dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None));
        announced.recv_timeout(Duration::from_secs(10)).unwrap();
        std::fs::write(
            root.0.join("late.md"),
            "# Late, rewritten by an outside writer\n",
        )
        .unwrap();
        let mid = observe(&registry, &root, &cache);
        resume.send(()).unwrap();
        let landed = door.join().unwrap();
        assert!(landed.is_ok(), "the door refused: {landed:?}");
        mid
    });
    ring.cycle_now(&root, &registry).unwrap();
    let fin = Root(fs::domain_snapshot(&root).unwrap().1.0);
    assert_ne!(pre, mid, "the reader saw the late rewrite");
    let name = |at: &Root| {
        [
            ("START", &start),
            ("PRE", &pre),
            ("MID", &mid),
            ("FIN", &fin),
        ]
        .into_iter()
        .find(|(_, root)| *root == at)
        .map_or_else(|| format!("{at:?}"), |(name, _)| name.to_owned())
    };
    let frames = ring.frames_after(0);
    assert_eq!(
        frames.last().map(|frame| &frame.delta.root_after),
        Some(&fin),
        "the cursor ends at the disk"
    );
    frames
        .iter()
        .map(|frame| {
            let mut paths: Vec<String> = frame
                .delta
                .files
                .iter()
                .map(|file| file.path.0.clone())
                .collect();
            paths.sort();
            (
                name(&frame.delta.root_before),
                name(&frame.delta.root_after),
                paths,
            )
        })
        .collect()
}

fn told(before: &str, after: &str, paths: &[&str]) -> Told {
    (
        before.to_owned(),
        after.to_owned(),
        paths.iter().map(|path| (*path).to_owned()).collect(),
    )
}

fn splice() -> Value {
    let mut op = edit("plan.md");
    op["op"] = json!("splice");
    op["force"] = json!(true);
    op
}

fn set() -> Value {
    json!({"op": "splice", "force": true, "files": [edit("plan.md"), edit("notes.md")]})
}

fn create() -> Value {
    json!({"op": "create", "path": "born.md", "body": "# Born\n"})
}

#[test]
fn a_splice_chains_onto_the_settle_frame_of_a_moved_memo() {
    assert_eq!(
        race(&splice(), true),
        [
            told("START", "MID", &["late.md", "other.md"]),
            told("MID", "FIN", &["plan.md"]),
        ]
    );
    assert_eq!(
        race(&splice(), false),
        [
            told("START", "MID", &["late.md"]),
            told("MID", "FIN", &["plan.md"]),
        ]
    );
}

#[test]
fn a_set_chains_onto_the_settle_frame_of_a_moved_memo() {
    assert_eq!(
        race(&set(), true),
        [
            told("START", "MID", &["late.md", "other.md"]),
            told("MID", "FIN", &["notes.md", "plan.md"]),
        ]
    );
    assert_eq!(
        race(&set(), false),
        [
            told("START", "MID", &["late.md"]),
            told("MID", "FIN", &["notes.md", "plan.md"]),
        ]
    );
}

/// Under C1 Option 1, `create` takes `root_before` from the settled chain head
/// (`DoorPlane::chain_head`), so it chains cleanly onto the settle frame.
#[test]
fn a_create_chains_onto_the_settle_frame_of_a_moved_memo() {
    assert_eq!(
        race(&create(), true),
        [
            told("START", "MID", &["late.md", "other.md"]),
            told("MID", "FIN", &["born.md"]),
        ]
    );
    assert_eq!(
        race(&create(), false),
        [
            told("START", "MID", &["late.md"]),
            told("MID", "FIN", &["born.md"]),
        ]
    );
}

/// A root or folder token covers more than the document the splice writes.
/// Queue the sibling change explicitly so this test never races OS delivery.
#[test]
fn a_wide_guard_absorbs_a_pending_outside_edit_before_splice() {
    for scope in [None, Some("area")] {
        let (_dir, root, registry) = setup();
        std::fs::create_dir(root.0.join("area")).unwrap();
        let target = root.0.join("area/notes.md");
        let before = "# Notes\n\nship by August\n";
        std::fs::write(&target, before).unwrap();
        let other = PathBuf::from("area/other.md");
        std::fs::write(root.0.join(&other), "# Other\n").unwrap();
        let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
        let mut request = edit("area/notes.md");
        request["op"] = json!("splice");
        request["force"] = json!(true);
        if let Some(folder) = scope {
            let cache = registry.domain_cache(&root.0);
            let fs::ScopeToken::Token(token) = cache
                .lock()
                .unwrap()
                .scope_token(Path::new(folder))
                .unwrap()
            else {
                panic!("expected a folder token");
            };
            request["guards"] = json!([{"scope": folder, "fingerprint": token.0}]);
        } else {
            request["if_root"] = json!(start.0);
        }
        std::fs::write(root.0.join(&other), "# Changed outside the daemon\n").unwrap();
        assert!(registry.note_dirty(&root.0, &[other]));
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let refusal = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None)
            .expect_err("the wider guard must refuse the change to its sibling");
        assert_eq!(refusal.code, ErrorCode::RootMismatch);
        assert_eq!(refusal.scope.as_deref(), scope);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }
}

#[test]
fn a_world_guarded_splice_refreshes_before_comparing_the_chain_head() {
    let (_dir, root, registry) = setup();
    registry.stream_ordered.store(true, Ordering::Relaxed);
    let ring = registry.ring(&root.0);
    let (start, _seq) = ring.prime(&root, &registry).unwrap();
    let feed = registry.live_feed(&root.0).expect("a live feed");
    let cookies_before = feed.cookie_written();

    // A fresh world guard lands after the feed barrier.
    let mut first = edit("notes.md");
    first["op"] = json!("splice");
    first["force"] = json!(true);
    first["if_root"] = json!(start.0);
    let first_op = wire_serve::decode::decode(first.as_object().unwrap(), Rev::V3).unwrap();
    let landed = dispatch_read(
        &registry,
        Some(&root.0),
        &mut None,
        Some(1),
        first_op,
        true,
        None,
    );
    assert!(landed.is_ok(), "fresh world guard commits: {landed:?}");
    assert!(feed.cookie_written() > cookies_before);

    // Second splice presenting the stale `start` root is refused `root_mismatch`.
    let mut stale = edit("plan.md");
    stale["op"] = json!("splice");
    stale["force"] = json!(true);
    stale["if_root"] = json!(start.0);
    let stale_op = wire_serve::decode::decode(stale.as_object().unwrap(), Rev::V3).unwrap();
    let refused = dispatch_read(
        &registry,
        Some(&root.0),
        &mut None,
        Some(2),
        stale_op,
        true,
        None,
    )
    .expect_err("stale if_root must refuse against advanced chain head");
    assert_eq!(refused.code, ErrorCode::RootMismatch, "{refused:?}");
}

/// Entry and in-lock work share one deadline. Each delay separately fits
/// inside it, but together they leave no time to admit a rename.
#[test]
fn splice_entry_wait_counts_against_the_final_rename_deadline() {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let (_, seq) = ring.prime(&root, &registry).unwrap();
    let cache = registry.domain_cache(&root.0);
    let (observing, resume) = ring.pause_next_door_observation();
    let op = wire_serve::decode::decode(splice().as_object().unwrap(), Rev::V3).unwrap();
    let refusal = thread::scope(|scope| {
        let held = cache.lock().unwrap();
        let (started, start) = std::sync::mpsc::channel();
        let (registry, root) = (&registry, &root);
        let door = scope.spawn(move || {
            started.send(()).unwrap();
            dispatch_read(registry, Some(&root.0), &mut None, Some(1), op, true, None)
        });
        start.recv_timeout(Duration::from_secs(10)).unwrap();
        thread::sleep(Duration::from_secs(4));
        drop(held);
        observing.recv_timeout(Duration::from_secs(10)).unwrap();
        thread::sleep(Duration::from_millis(4500));
        resume.send(()).unwrap();
        door.join()
            .unwrap()
            .expect_err("the deadline expired during preparation")
    });
    assert_eq!(refusal.code, ErrorCode::WorkspaceBusy);
    assert!(refusal.message.unwrap().contains("nothing was committed"));
    assert_eq!(ring.seq(), seq);
    assert_eq!(
        std::fs::read_to_string(root.0.join("plan.md")).unwrap(),
        PLAN
    );
}

/// A guarded splice that ran out of time asks the feed with none left. That
/// is its own lateness: the stream still vouches for everybody else.
#[test]
fn a_splice_out_of_time_does_not_put_the_feed_in_doubt() {
    let (_dir, root, registry) = setup();
    registry.stream_ordered.store(true, Ordering::Relaxed);
    let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
    let feed = registry.live_feed(&root.0).expect("a live feed");
    let vouched = || feed.cookie_barrier(&root.0, Duration::from_secs(10));
    assert_eq!(vouched(), crate::feed::CookieOutcome::Seen);
    let mut request = edit("notes.md");
    request["op"] = json!("splice");
    request["if_root"] = json!(start.0);
    during_preparation(|| thread::sleep(Duration::from_millis(8100)));
    let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
    let refusal = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None)
        .expect_err("out of time");
    assert_eq!(refusal.code, ErrorCode::WorkspaceBusy, "{refusal:?}");
    assert_eq!(vouched(), crate::feed::CookieOutcome::Seen);
}

/// With no live feed nothing reports a sibling edited after the guards were
/// observed. The stale guard is not admitted, and the sibling's writer is
/// not lost behind it.
#[test]
fn a_wide_guard_sees_a_sibling_edited_during_preparation_without_a_feed() {
    for scope in [None, Some("area")] {
        let (_dir, root, registry) = setup();
        std::fs::create_dir(root.0.join("area")).unwrap();
        let target = root.0.join("area/notes.md");
        let before = "# Notes\n\nship by August\n";
        std::fs::write(&target, before).unwrap();
        let sibling = root.0.join("area/other.md");
        std::fs::write(&sibling, "# Other\n").unwrap();
        let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
        registry.fail_feed(&root.0);
        assert!(registry.live_feed(&root.0).is_none());

        let mut request = edit("area/notes.md");
        request["op"] = json!("splice");
        if let Some(folder) = scope {
            let cache = registry.domain_cache(&root.0);
            let fs::ScopeToken::Token(token) = cache
                .lock()
                .unwrap()
                .scope_token(Path::new(folder))
                .unwrap()
            else {
                panic!("expected a folder token");
            };
            request["guards"] = json!([{"scope": folder, "fingerprint": token.0}]);
        } else {
            request["if_root"] = json!(start.0);
        }
        during_preparation(move || {
            std::fs::write(&sibling, "# Changed during preparation\n").unwrap();
        });
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let refusal = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None)
            .expect_err("a guard nobody can vouch for is not admitted");
        assert!(
            matches!(
                refusal.code,
                ErrorCode::RootMismatch | ErrorCode::WorkspaceBusy
            ),
            "{refusal:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }
}

/// The same workspace, left alone: a dead feed does not refuse for ever.
#[test]
fn a_wide_guard_that_holds_is_admitted_without_a_feed() {
    let (_dir, root, registry) = setup();
    let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
    registry.fail_feed(&root.0);
    let mut request = edit("notes.md");
    request["op"] = json!("splice");
    request["if_root"] = json!(start.0);
    let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
    let landed = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
    assert!(landed.is_ok(), "the guard holds: {landed:?}");
}

/// The memo is behind the disk and the caller is not: its token names the
/// disk as it stands, so the door brings the memo up to date and admits it.
#[test]
fn a_root_newer_than_the_memo_is_admitted() {
    for door in ["splice", "create"] {
        let (_dir, root, registry) = setup();
        registry.ring(&root.0).prime(&root, &registry).unwrap();
        registry.fail_feed(&root.0);
        std::fs::write(root.0.join("other.md"), "# Other, moved\n").unwrap();
        let now = fs::domain_snapshot(&root).unwrap().1.0;
        let mut request = match door {
            "splice" => edit("notes.md"),
            _ => json!({"path": "born.md", "body": "# Born\n"}),
        };
        request["op"] = json!(door);
        request["if_root"] = json!(now);
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let landed = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
        assert!(landed.is_ok(), "{door}: the guard holds: {landed:?}");
    }
}

/// A guard that says a folder is absent, and another writer who creates it
/// during preparation with its event queued: the folder is there at commit.
#[test]
fn an_absent_guard_sees_a_folder_born_after_the_refresh() {
    let (_dir, root, registry) = setup();
    registry.ring(&root.0).prime(&root, &registry).unwrap();
    let registry = Arc::new(registry);
    let mut request = edit("notes.md");
    request["op"] = json!("splice");
    request["force"] = json!(true);
    request["guards"] = json!([{"scope": "born", "fingerprint": "absent"}]);
    let (at, hinted) = (root.0.clone(), Arc::clone(&registry));
    after_refresh(move || {
        std::fs::create_dir(at.join("born")).unwrap();
        std::fs::write(at.join("born/page.md"), "# Born\n").unwrap();
        assert!(hinted.note_dirty(&at, &[PathBuf::from("born/page.md")]));
    });
    let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
    let refusal = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None)
        .expect_err("the folder is there");
    assert_eq!(refusal.code, ErrorCode::RootMismatch, "{refusal:?}");
    assert_eq!(refusal.scope.as_deref(), Some("born"));
    assert!(
        std::fs::read_to_string(root.0.join("notes.md"))
            .unwrap()
            .contains("ship by August")
    );
}

/// The splice's own target, edited by another writer during preparation with
/// no feed to report it: its live bytes refute the workspace guard. A pin
/// riding the splice changes nothing about that.
fn world_guard_against_an_edit_of_the_target(pinned: bool) {
    let (_dir, root, registry) = setup();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root.0)
        .status();
    assert!(git.unwrap().success());
    let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
    registry.fail_feed(&root.0);
    let mut request = json!({
        "op": "splice", "path": "plan.md", "if_root": start.0,
        "edits": [{
            "target": {"hpath": [{"h": "Goals"}]},
            "edit": {"put": {"at": "content", "text": "\nplanned on the old read\n"}},
        }],
    });
    if pinned {
        request["pin"] = json!({"target": "notes.md", "selector": {"hpath": [{"h": "Notes"}]}});
    }
    let theirs = "# Goals\n\nanother writer's line\n";
    let target = root.0.join("plan.md");
    let edited = target.clone();
    after_refresh(move || std::fs::write(&edited, theirs).unwrap());
    let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
    let result = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        theirs,
        "{result:?}"
    );
    let refusal = result.expect_err("the guard is stale");
    assert_eq!(refusal.code, ErrorCode::RootMismatch, "{refusal:?}");
}

#[test]
fn a_world_guard_sees_an_unreported_edit_of_its_target() {
    world_guard_against_an_edit_of_the_target(false);
}

#[test]
fn a_world_guard_sees_an_unreported_edit_of_its_target_beside_a_pin() {
    world_guard_against_an_edit_of_the_target(true);
}

/// A retire takes the same branch as a pin: the page it edits was changed by
/// another writer, no event says so, and the workspace guard is stale.
#[test]
fn a_world_guard_sees_an_unreported_edit_of_its_target_beside_a_retire() {
    let (_dir, root, registry) = setup();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root.0)
        .status();
    assert!(git.unwrap().success());
    let pin = json!({"target": "notes.md", "selector": {"hpath": [{"h": "Notes"}]}});
    let send = |request: Value| {
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None)
    };
    send(json!({"op": "splice", "path": "plan.md", "pin": pin.clone()})).expect("the pin lands");
    let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
    registry.fail_feed(&root.0);
    let target = root.0.join("plan.md");
    let theirs = std::fs::read_to_string(&target)
        .unwrap()
        .replace("ship by August", "another writer's line");
    let (edited, text) = (target.clone(), theirs.clone());
    after_refresh(move || std::fs::write(&edited, text).unwrap());
    let mut retire = pin;
    retire["retire"] = json!(true);
    let refusal = send(json!({
        "op": "splice", "path": "plan.md", "if_root": start.0, "pin": retire,
    }))
    .expect_err("the guard is stale");
    assert_eq!(refusal.code, ErrorCode::RootMismatch, "{refusal:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), theirs);
}

/// Another writer saves the page after a pin or a retire has loaded it. The
/// lock block's place was taken from the older text, so the write refuses,
/// and a pin leaves no anchor in its target.
#[test]
fn a_pin_keeps_an_edit_saved_after_it_loaded_the_page() {
    for case in ["first pin", "second pin", "retire"] {
        let (_dir, root, registry) = setup();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root.0)
            .status();
        assert!(git.unwrap().success());
        let request = |retire: bool| {
            let mut pin = json!({"target": "notes.md", "selector": {"hpath": [{"h": "Notes"}]}});
            if retire {
                pin["retire"] = json!(true);
            }
            let request = json!({"op": "splice", "path": "plan.md", "pin": pin, "force": retire});
            wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap()
        };
        let send = |op| dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
        if case != "first pin" {
            send(request(false)).expect("the pin lands");
        }
        let page = root.0.join("plan.md");
        let notes = std::fs::read_to_string(root.0.join("notes.md")).unwrap();
        let theirs = format!("their line\n{}", std::fs::read_to_string(&page).unwrap());
        // The door parks where it reads the chain's head, its page loaded.
        let ring = registry.ring(&root.0);
        let (announced, resume) = ring.pause_next_door_observation();
        let op = request(case == "retire");
        let result = thread::scope(|scope| {
            let door = scope.spawn(|| send(op));
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::write(&page, &theirs).unwrap();
            resume.send(()).unwrap();
            door.join().unwrap()
        });
        assert_eq!(
            std::fs::read_to_string(&page).unwrap(),
            theirs,
            "{case}: {result:?}"
        );
        let refusal = result.expect_err(case);
        assert_eq!(refusal.code, ErrorCode::WriteConflict, "{case}");
        assert_eq!(
            std::fs::read_to_string(root.0.join("notes.md")).unwrap(),
            notes,
            "{case}"
        );
    }
}

#[cfg(test)]
type PauseSlot = Arc<std::sync::Mutex<Option<crate::feed::EventDeliveryPause>>>;

/// Review row 3 (`ring.rs`): a sibling edited after `DoorFeed::refresh` whose
/// ordered-feed event has not been delivered yet is waited on via a bounded
/// vouched probe under the write lock, so a wide guard (`if_root` or a folder
/// premise) refuses `root_mismatch` instead of admitting on a stale root.
#[test]
fn a_wide_guard_waits_for_a_sibling_edit_whose_event_is_still_in_flight() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    for use_folder_guard in [false, true] {
        let (_dir, root, registry) = setup();
        std::fs::create_dir_all(root.0.join("sub")).unwrap();
        std::fs::write(root.0.join("sub/sib.md"), "# Sib\n\ninitial\n").unwrap();
        let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
        if !registry.has_ordered_live_feed(&root.0) {
            return;
        }
        let feed = registry.live_feed(&root.0).expect("live feed");
        let mut request = edit("plan.md");
        request["op"] = json!("splice");
        request["force"] = json!(true);
        if use_folder_guard {
            let cache = registry.domain_cache(&root.0);
            let fs::ScopeToken::Token(token) =
                cache.lock().unwrap().scope_token(Path::new("sub")).unwrap()
            else {
                panic!("expected a folder token");
            };
            request["guards"] = json!([{"scope": "sub", "fingerprint": token.0}]);
        } else {
            request["if_root"] = json!(start.0);
        }

        let pause_slot: PauseSlot = Arc::new(std::sync::Mutex::new(None));
        let target_cookie = Arc::new(AtomicU64::new(u64::MAX));
        let done = Arc::new(AtomicBool::new(false));

        let edited = if use_folder_guard {
            root.0.join("sub/sib.md")
        } else {
            root.0.join("notes.md")
        };
        let hook_pause = Arc::clone(&pause_slot);
        let hook_feed = Arc::clone(&feed);
        let hook_cookie = Arc::clone(&target_cookie);
        after_refresh(move || {
            let pause = hook_feed.pause_event_delivery();
            *hook_pause.lock().unwrap() = Some(pause);
            std::fs::write(&edited, "# Moved\n\nin-flight sibling edit\n").unwrap();
            hook_cookie.store(hook_feed.cookie_written(), Ordering::Release);
        });

        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let result = thread::scope(|scope| {
            let rel_pause = Arc::clone(&pause_slot);
            let rel_feed = Arc::clone(&feed);
            let rel_cookie = Arc::clone(&target_cookie);
            let rel_done = Arc::clone(&done);
            let releaser = scope.spawn(move || {
                loop {
                    if rel_done.load(Ordering::Acquire) {
                        break;
                    }
                    let base = rel_cookie.load(Ordering::Acquire);
                    if base != u64::MAX && rel_feed.cookie_written() > base {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                drop(rel_pause.lock().unwrap().take());
            });
            let out = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
            done.store(true, Ordering::Release);
            releaser.join().unwrap();
            out
        });

        let refusal = result.expect_err("in-flight sibling edit must refute stale wide guard");
        assert_eq!(
            refusal.code,
            ErrorCode::RootMismatch,
            "folder={use_folder_guard}: {refusal:?}"
        );
        assert!(
            std::fs::read_to_string(root.0.join("plan.md"))
                .unwrap()
                .contains("ship by August"),
            "plan.md must stay untouched"
        );
    }
}

/// Review row 3 (`ring.rs`): when the bounded vouched probe under the write
/// lock misses (here `.meridian/cookies` is blocked after `refresh`), the door
/// drops the write lock and refreshes once more outside it, catching a sibling
/// edit whose event is still held back.
#[test]
fn a_wide_guard_vouch_miss_drops_flock_and_refreshes_outside() {
    let (_dir, root, registry) = setup();
    let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let feed = registry.live_feed(&root.0).expect("live feed");
    let mut request = edit("plan.md");
    request["op"] = json!("splice");
    request["force"] = json!(true);
    request["if_root"] = json!(start.0);

    let pause_slot: PauseSlot = Arc::new(std::sync::Mutex::new(None));
    let hook_pause = Arc::clone(&pause_slot);
    let hook_feed = Arc::clone(&feed);
    let ws = root.0.clone();
    after_refresh(move || {
        // Hold watcher events until after dispatch so only the unlocked floor
        // refresh on the vouch-miss retry can observe the sibling edit.
        *hook_pause.lock().unwrap() = Some(hook_feed.pause_event_delivery());
        let cookies = ws.join(".meridian/cookies");
        let _ = std::fs::remove_dir_all(&cookies);
        std::fs::create_dir_all(ws.join(".meridian")).unwrap();
        std::fs::write(&cookies, "block cookie probe").unwrap();
        std::fs::write(
            ws.join("notes.md"),
            "# Notes\n\nmissed-vouch sibling edit\n",
        )
        .unwrap();
    });

    let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
    let result = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
    drop(pause_slot.lock().unwrap().take());

    let refusal = result.expect_err("vouch-miss unlocked refresh must catch sibling edit");
    assert_eq!(refusal.code, ErrorCode::RootMismatch, "{refusal:?}");
    assert!(
        std::fs::read_to_string(root.0.join("plan.md"))
            .unwrap()
            .contains("ship by August")
    );
}

/// Review row 3 (`ring.rs`): a dead or persistently unvouchable feed does not
/// brick a wide-guard write on a fresh root; after the bounded retry, the
/// write is still admitted.
#[test]
fn a_wide_guard_on_dead_or_unvouchable_feed_still_commits_on_fresh_root() {
    for dead_feed in [true, false] {
        let (_dir, root, registry) = setup();
        let (start, _) = registry.ring(&root.0).prime(&root, &registry).unwrap();
        if dead_feed {
            registry.fail_feed(&root.0);
        } else {
            let cookies = root.0.join(".meridian/cookies");
            let _ = std::fs::remove_dir_all(&cookies);
            std::fs::create_dir_all(root.0.join(".meridian")).unwrap();
            std::fs::write(&cookies, "block cookie probe").unwrap();
        }
        let mut request = edit("plan.md");
        request["op"] = json!("splice");
        request["force"] = json!(true);
        request["if_root"] = json!(start.0);
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let result = dispatch_read(&registry, Some(&root.0), &mut None, Some(1), op, true, None);
        assert!(
            result.is_ok(),
            "dead_feed={dead_feed}: fresh wide guard must stay admitted, got {result:?}"
        );
        assert!(
            std::fs::read_to_string(root.0.join("plan.md"))
                .unwrap()
                .contains("ship by September")
        );
    }
}

/// Review row 3 (`ring.rs`): verify `door_observation_vouched` returns promptly
/// on a healthy ordered feed and stays bounded on both blocked-cookie and
/// stalled-feed misses, printing latencies under `--nocapture` for the card.
#[test]
fn a_wide_guard_vouch_probe_measures_healthy_and_miss_overhead() {
    let (_dir, root, registry) = setup();
    let _ = registry.ring(&root.0).prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let budget = Duration::from_millis(250);

    let mut healthy_us = Vec::new();
    for _ in 0..10 {
        let t0 = Instant::now();
        assert_eq!(
            registry
                .door_observation_vouched_bounded(&root.0, &cache, budget)
                .expect("healthy bounded probe"),
            wire_serve::write::VouchWide::Vouched,
            "healthy ordered feed must vouch"
        );
        healthy_us.push(t0.elapsed().as_micros());
    }
    healthy_us.sort_unstable();

    let feed = registry.live_feed(&root.0).expect("live feed");
    let pause = feed.pause_event_delivery();
    let t_stalled = Instant::now();
    assert_eq!(
        registry
            .door_observation_vouched_bounded(&root.0, &cache, budget)
            .expect("stalled bounded probe"),
        wire_serve::write::VouchWide::Missed,
        "stalled feed must miss within budget"
    );
    let stalled_ms = t_stalled.elapsed().as_millis();
    drop(pause);

    let cookies = root.0.join(".meridian/cookies");
    let _ = std::fs::remove_dir_all(&cookies);
    std::fs::create_dir_all(root.0.join(".meridian")).unwrap();
    std::fs::write(&cookies, "block").unwrap();
    let t_blocked = Instant::now();
    assert_eq!(
        registry
            .door_observation_vouched_bounded(&root.0, &cache, budget)
            .expect("blocked bounded probe"),
        wire_serve::write::VouchWide::Missed,
        "blocked cookies dir must miss immediately"
    );
    let blocked_us = t_blocked.elapsed().as_micros();

    eprintln!(
        "wide-guard vouch probe: healthy_us(n=10) min={} p50={} max={} | stalled_miss_ms={} | blocked_miss_us={}",
        healthy_us[0],
        healthy_us[healthy_us.len() / 2],
        healthy_us[healthy_us.len() - 1],
        stalled_ms,
        blocked_us,
    );
}

/// PR #694 R1 P1: `DoorPlane::vouch_wide` runs under `.meridian/write.lock`, so
/// it must NEVER invoke `ApplyMode::Full` / `Rung::Rebaseline` on a queued
/// `Pending::All(InstanceChange)`. It must requeue `Pending::All` intact and
/// return `VouchWide::Missed` so `acquire_and_vouch_with_sql` drops the flock
/// and refreshes outside it.
#[test]
fn a_wide_guard_vouch_requeues_pending_all_without_rebaselining_under_flock() {
    use wire_serve::write::{DoorFeed, VouchWide};

    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");
    let instance_id = cache.lock().unwrap().instance_id();

    // Queue `Pending::All(InstanceChange)` in the window AFTER `cookie_probe_outcome`
    // returns `Seen` and BEFORE `feed.take()` runs, by holding `feed.lock_apply`
    // across the probe until `cookie_seen()` advances.
    let seen_before = feed.cookie_seen();
    let apply_guard = feed.lock_apply(None).expect("acquire apply_gate");
    let outcome = thread::scope(|s| {
        let reg_ref = &registry;
        let root_ref = &root;
        let ring_ref = &ring;
        let cache_ref = &cache;
        let handle = s.spawn(move || {
            let plane = crate::ring::DoorPlane::new(reg_ref, root_ref, ring_ref, cache_ref);
            plane.vouch_wide()
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while feed.cookie_seen() == seen_before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            feed.cookie_seen() > seen_before,
            "vouch_wide must observe ProbeOutcome::Seen"
        );
        feed.rescan(crate::feed::RescanCause::InstanceChange);
        drop(apply_guard);
        handle
            .join()
            .unwrap()
            .expect("vouch_wide must not error on Pending::All")
    });
    assert_eq!(
        outcome,
        VouchWide::Missed,
        "Pending::All(InstanceChange) must return VouchWide::Missed, not vouch via rebaseline"
    );
    assert_eq!(
        cache.lock().unwrap().instance_id(),
        instance_id,
        "Rung::Rebaseline must not have run under .meridian/write.lock"
    );
    assert!(
        matches!(
            feed.take(),
            crate::feed::Pending::All(crate::feed::RescanCause::InstanceChange)
        ),
        "Pending::All(InstanceChange) must stay requeued for unlocked refresh"
    );
}

/// PR #694 R1 P2: when an ordered live feed is already in standing cookie
/// holdoff, `vouch_wide` must return `VouchWide::NotApplicable` rather than
/// `Missed`, avoiding a redundant second full-corpus floor sweep on every
/// wide-guard write during holdoff.
#[test]
fn a_wide_guard_vouch_returns_not_applicable_during_cookie_holdoff() {
    use wire_serve::write::{DoorFeed, VouchWide};

    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");
    feed.trigger_cookie_holdoff_for_test();
    assert!(
        feed.in_cookie_holdoff(),
        "test seam must put feed into standing cookie holdoff"
    );

    let plane = crate::ring::DoorPlane::new(&registry, &root, &ring, &cache);
    let outcome = plane
        .vouch_wide()
        .expect("vouch_wide must not error during holdoff");
    assert_eq!(
        outcome,
        VouchWide::NotApplicable,
        "standing cookie holdoff must return NotApplicable instead of triggering a second floor sweep"
    );
}

/// PR #694 R2 P1: when an ordered live feed is degraded (`incomplete_watch_count() > 0`
/// / `degraded_cause().is_some()`), `door_observation_vouched_bounded` (`DoorPlane::vouch_wide`)
/// must return `VouchWide::NotApplicable` immediately without writing a cookie or
/// running `look_at_unwatched` walks under `.meridian/write.lock`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_wide_guard_vouch_returns_not_applicable_when_feed_degraded_with_unwatched_dir() {
    use wire_serve::write::{DoorFeed, VouchWide};

    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");

    // Force an unwatched directory populated with 500 markdown files so any
    // accidental `cookie_probe_outcome` -> `look_at_unwatched` walk under
    // `.meridian/write.lock` has measurable hold time.
    feed.set_fail_adds_max_watches(true);
    let late = root.0.join("late");
    std::fs::create_dir(&late).unwrap();
    for i in 0..500 {
        std::fs::write(
            late.join(format!("f{i:03}.md")),
            format!("# F{i}\n\nbody\n"),
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        feed.incomplete_watch_count() >= 1,
        "test must establish at least one unwatched directory"
    );
    assert!(
        feed.degraded_cause().is_some(),
        "unwatched directory must report degraded_cause().is_some()"
    );

    let plane = crate::ring::DoorPlane::new(&registry, &root, &ring, &cache);
    let cookies_before = feed.cookie_written();
    let lock = fs::WriteLock::acquire(&root).expect("acquire write.lock");
    let hold_started = Instant::now();
    let outcome = plane
        .vouch_wide()
        .expect("vouch_wide must not error on degraded feed");
    let hold_elapsed = hold_started.elapsed();
    drop(lock);
    let cookies_written = feed.cookie_written().saturating_sub(cookies_before);

    eprintln!(
        "wide-guard degraded vouch_wide (unwatched dir, 500 files): outcome={outcome:?} write_lock_hold_us={} cookies_written={cookies_written}",
        hold_elapsed.as_micros(),
    );
    assert_eq!(
        outcome,
        VouchWide::NotApplicable,
        "degraded feed (unwatched dir) must return NotApplicable at entry instead of running cookie_probe_outcome + look_at_unwatched under write.lock"
    );
    assert_eq!(
        cookies_written, 0,
        "degraded feed must not write a cookie or walk unwatched dirs under write.lock"
    );
}

/// PR #694 R3 P1 #2: `enter_unlisted_bounded` must refuse an unwatched diff
/// exceeding `max_dirty` (or `DIRTY_CAP`) under `sync.state` without collapsing
/// `s.doubt`, noting a loss, or dropping `unwatched.looked`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn enter_unlisted_bounded_refuses_over_cap_without_collapsing_or_dropping_looked() {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");

    feed.set_fail_adds_max_watches(true);
    let late = root.0.join("late");
    std::fs::create_dir(&late).unwrap();
    for i in 0..8 {
        std::fs::write(
            late.join(format!("u{i:02}.md")),
            format!("# U{i}\n\nbody\n"),
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(feed.incomplete_watch_count() >= 1);
    assert_eq!(
        feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(
        feed.has_unwatched_looked(),
        "cookie_barrier must queue unwatched.looked for late/"
    );

    let mut memo = cache.lock().unwrap();
    let losses_before = memo.pending_losses();
    let err = feed
        .enter_unlisted_bounded(&mut memo, true, Some(4))
        .expect_err("8 differing unwatched files must refuse against max_dirty=4");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        memo.pending_losses(),
        losses_before,
        "refused enter_unlisted_bounded must not note_loss"
    );
    assert!(
        !feed.in_doubt(),
        "refused enter_unlisted_bounded must not collapse feed into doubt"
    );
    assert!(
        feed.has_unwatched_looked(),
        "refused enter_unlisted_bounded must restore unwatched.looked intact"
    );
    // Subsequent unbounded enter_unlisted still sees and enters all 8 files.
    let looked = feed.enter_unlisted(&mut memo);
    assert!(!looked.is_empty());
    let pending = feed.take();
    assert!(
        matches!(
            &pending,
            crate::feed::Pending::Paths(paths) | crate::feed::Pending::Updates { paths, .. }
                if paths.len() >= 8
        ),
        "expected >=8 paths after unbounded enter_unlisted, got {pending:?}"
    );
}

/// PR #737 R1 P1 #1 (`registry.rs:2055-2068` + `feed/unwatched.rs:643-730`):
/// A concurrent watcher event arriving while `apply_pending_and_lock_inner`
/// transitions from `enter_unlisted` to `take` under `BoundedNonCollapsing` /
/// `NonCollapsing` must NOT overflow `s.dirty` (`Overflow` collapse + `note_loss`),
/// must NOT leak synthetic unwatched `differ` paths into `s.dirty`, and must
/// NOT bump `unwatched.epoch` on a refused attempt.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn pr737_r1_p1_enter_unlisted_take_toctou_must_not_overflow_or_leak_synthetic_paths() {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");

    // Create an unwatched directory with 3 differing files so `unwatched.looked`
    // holds synthetic unwatched diffs.
    feed.set_fail_adds_max_watches(true);
    let late = root.0.join("late");
    std::fs::create_dir(&late).unwrap();
    for i in 0..3 {
        std::fs::write(
            late.join(format!("u{i:02}.md")),
            format!("# U{i}\n\nbody\n"),
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(feed.incomplete_watch_count() >= 1);
    assert_eq!(
        feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(feed.has_unwatched_looked());

    // Drain any watcher events from creating `late/` before seeding our exact
    // watched dirty count (keeping `unwatched.looked` intact via `feed.take()`).
    let _ = feed.take();
    // Pre-fill `s.dirty` with 253 watched paths (253 + 3 synthetic == 256 ==
    // MAX_VOUCH_DIRTY_PATHS), so entry checks pass, then inject 1 concurrent
    // watcher event at the enter->take pause boundary to push past 256.
    let watched: Vec<PathBuf> = (0..253)
        .map(|i| PathBuf::from(format!("w{i:04}.md")))
        .collect();
    feed.note_dirty(watched.iter().map(PathBuf::as_path));

    let epoch_before = feed.unwatched_epoch_for_test();
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    feed.set_pause_before_enter_take(arrived_tx, release_rx);

    let err = thread::scope(|scope| {
        let h = scope.spawn(|| {
            registry
                .apply_pending_and_lock_with_mode_checked_ref(
                    &root.0,
                    &cache,
                    &cache,
                    &feed,
                    Some(Duration::from_secs(5)),
                    crate::registry::ApplyMode::BoundedNonCollapsing,
                )
                .map(|_| ())
        });
        if let Err(e) = arrived_rx.recv_timeout(Duration::from_secs(2)) {
            let _ = release_tx.send(());
            let res = h.join().unwrap();
            panic!(
                "apply did not hit pause_before_enter_take ({e:?}); res={res:?}, in_doubt={}, has_looked={}",
                feed.in_doubt(),
                feed.has_unwatched_looked(),
            );
        }
        feed.note_dirty([Path::new("concurrent_watcher_overflow.md")]);
        let _ = release_tx.send(());
        h.join().unwrap()
    })
    .expect_err("concurrent watcher event pushing batch past 256 must refuse WouldBlock");

    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        !feed.in_doubt(),
        "refused BoundedNonCollapsing apply must not collapse feed into doubt"
    );
    assert!(
        feed.has_unwatched_looked(),
        "refused BoundedNonCollapsing apply must restore unwatched.looked intact"
    );
    assert_eq!(
        feed.unwatched_epoch_for_test(),
        epoch_before,
        "refused BoundedNonCollapsing apply must NOT bump unwatched.epoch"
    );
    assert!(
        !feed.dirty_contains_for_test(Path::new("late/u00.md")),
        "refused BoundedNonCollapsing apply must NOT leak synthetic unwatched path into s.dirty"
    );
}

/// PR #737 R1 P1 #2 (`registry.rs:2398-2450`):
/// `PendingRollback` and bounded/non-collapsing `Retry` refusals must NOT
/// requeue synthetic unwatched paths (`differ`/`extra`) into `s.dirty` beside
/// `restore_unwatched_looked(looked)`: if live watcher events fill `s.dirty`
/// close to `DIRTY_CAP` while off-lock, requeuing synthetic paths overflows
/// `DIRTY_CAP` and collapses `s.doubt = Some(Overflow)` on a non-collapsing mode.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
#[allow(clippy::too_many_lines)]
fn pr737_r1_p1_rollback_and_retry_must_not_requeue_synthetic_unwatched_paths() {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");

    feed.set_fail_adds_max_watches(true);
    let late = root.0.join("late");
    std::fs::create_dir(&late).unwrap();
    for i in 0..4 {
        std::fs::write(
            late.join(format!("u{i:02}.md")),
            format!("# U{i}\n\nbody\n"),
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(feed.incomplete_watch_count() >= 1);
    assert_eq!(
        feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(feed.has_unwatched_looked());

    // Drain any watcher events from creating `late/` (keeping `unwatched.looked`
    // intact), then queue 1 real watcher path so `apply_paths_unlocked_inner`
    // runs with 1 watcher path + 4 synthetic unwatched paths.
    let _ = feed.take();
    feed.note_dirty([Path::new("plan.md")]);

    // Case A: `PendingRollback::drop` on budget expiry while `s.dirty` holds
    // `DIRTY_CAP - 2` live watcher paths (room for 1 watcher path `plan.md`,
    // NO room for 4 synthetic `late/u00..u03.md` paths).
    {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() =
            Some((root.0.clone(), arrived_tx, release_rx));

        let err = thread::scope(|scope| {
            let h = scope.spawn(|| {
                registry
                    .apply_pending_and_lock_with_mode_checked_ref(
                        &root.0,
                        &cache,
                        &cache,
                        &feed,
                        Some(Duration::from_millis(200)),
                        crate::registry::ApplyMode::BoundedNonCollapsing,
                    )
                    .map(|_| ())
            });
            if let Err(e) = arrived_rx.recv_timeout(Duration::from_secs(2)) {
                let _ = release_tx.send(());
                let res = h.join().unwrap();
                panic!(
                    "Case A did not hit pause_in_feed_apply ({e:?}); res={res:?}, in_doubt={}, has_looked={}",
                    feed.in_doubt(),
                    feed.has_unwatched_looked(),
                );
            }

            // Hold `cache` past the 200 ms budget and fill `s.dirty` to
            // `DIRTY_CAP - 2` with live watcher events.
            let hold = cache.lock().unwrap();
            let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 2))
                .map(|i| PathBuf::from(format!("live_{i:04}.md")))
                .collect();
            feed.note_dirty(live.iter().map(PathBuf::as_path));
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(260));
            drop(hold);
            h.join().unwrap()
        })
        .expect_err("budget expiry while cache held must return WouldBlock");

        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
        assert!(
            !feed.in_doubt(),
            "PendingRollback must NOT requeue synthetic unwatched paths and overflow DIRTY_CAP into doubt"
        );
        assert!(
            feed.has_unwatched_looked(),
            "PendingRollback must restore unwatched.looked intact"
        );
        assert!(
            !feed.dirty_contains_for_test(Path::new("late/u00.md")),
            "PendingRollback must NOT leak synthetic unwatched path into s.dirty"
        );
    }

    // Drain `s.dirty` back to clean and re-test Case B: `CommitPathsOutcome::Retry`
    // cold-memo refusal with `s.dirty` at `DIRTY_CAP - 2`.
    let _ = feed.take();
    feed.note_dirty([Path::new("plan.md")]);
    {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() =
            Some((root.0.clone(), arrived_tx, release_rx));

        let err = thread::scope(|scope| {
            let h = scope.spawn(|| {
                registry
                    .apply_pending_and_lock_with_mode_checked_ref(
                        &root.0,
                        &cache,
                        &cache,
                        &feed,
                        Some(Duration::from_secs(5)),
                        crate::registry::ApplyMode::BoundedNonCollapsing,
                    )
                    .map(|_| ())
            });
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("apply_paths_unlocked_inner must park at pause_in_feed_apply");

            // Invalidate `memo` so `commit_paths_apply` returns `Retry` on a
            // cold memo (`overlay_scope().is_err()`), and fill `s.dirty` to
            // `DIRTY_CAP - 2`.
            {
                let mut memo = cache.lock().unwrap();
                memo.invalidate_for_reobserve(&[Path::new("plan.md")]);
            }
            let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 2))
                .map(|i| PathBuf::from(format!("retry_live_{i:04}.md")))
                .collect();
            feed.note_dirty(live.iter().map(PathBuf::as_path));
            let _ = release_tx.send(());
            h.join().unwrap()
        })
        .expect_err("cold-memo Retry under BoundedNonCollapsing must refuse WouldBlock");

        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
        assert!(
            !feed.in_doubt(),
            "Retry refusal must NOT requeue synthetic unwatched paths and overflow DIRTY_CAP into doubt"
        );
        assert!(
            feed.has_unwatched_looked(),
            "Retry refusal must restore unwatched.looked intact"
        );
        assert!(
            !feed.dirty_contains_for_test(Path::new("late/u00.md")),
            "Retry refusal must NOT leak synthetic unwatched path into s.dirty"
        );
    }
}

/// PR #743 R1 P1 #1 (`feed.rs:2353-2383` non-Linux + `registry.rs:2076,9633` older):
/// Bounded / non-collapsing refusal must inspect `sync.state` atomically WITHOUT
/// releasing `sync.state` between `take()` and `requeue_pending()`. Releasing
/// `sync.state` transiently clears `s.doubt` (letting `feed.in_doubt()` return
/// `false` and `feed.age_mark()` mint a false-complete mark) and transiently
/// drains `s.dirty` on a `> MAX_VOUCH_DIRTY_PATHS` refusal.
///
/// Runs cfg-independently (exercises `!has_unwatched_looked()` in
/// `apply_pending_and_lock_inner`, which shares `WorkspaceFeed::take_bounded`
/// with non-Linux `enter_unlisted_and_take_bounded` and
/// `door_observation_vouched_strict`).
#[test]
#[allow(clippy::too_many_lines)]
fn pr743_r1_p1_1_bounded_take_must_be_atomic_without_requeue_gap() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");
    let _ = feed.take();

    // Part A: open `s.doubt` under `NonCollapsing` refusals must NEVER
    // transiently clear `s.doubt` (observable via `feed.in_doubt()`).
    feed.rescan(crate::feed::RescanCause::Overflow);
    assert!(feed.in_doubt());

    let stop = Arc::new(AtomicBool::new(false));
    let false_clean_doubt = Arc::new(AtomicUsize::new(0));
    let saw_complete_age_mark = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        let stop_r = Arc::clone(&stop);
        let feed_r = Arc::clone(&feed);
        let doubt_hits = Arc::clone(&false_clean_doubt);
        let mark_hits = Arc::clone(&saw_complete_age_mark);
        let observer = scope.spawn(move || {
            while !stop_r.load(Ordering::Relaxed) {
                if !feed_r.in_doubt() {
                    doubt_hits.fetch_add(1, Ordering::Relaxed);
                }
                let mark = feed_r.age_mark();
                if feed_r.first_change_since(mark).is_some() {
                    mark_hits.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        for _ in 0..2_000 {
            let err = registry
                .apply_pending_and_lock_with_mode_checked_ref(
                    &root.0,
                    &cache,
                    &cache,
                    &feed,
                    Some(Duration::from_secs(2)),
                    crate::registry::ApplyMode::NonCollapsing,
                )
                .map(|_| ())
                .expect_err("NonCollapsing must refuse open doubt");
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            if false_clean_doubt.load(Ordering::Relaxed) > 0 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        observer.join().unwrap();
    });

    let doubt_gaps = false_clean_doubt.load(Ordering::Relaxed);
    let mark_gaps = saw_complete_age_mark.load(Ordering::Relaxed);
    eprintln!(
        "pr743_r1_p1_1 doubt-clear gap: false_clean_doubt={doubt_gaps}, false_complete_age_mark={mark_gaps}"
    );
    assert_eq!(
        doubt_gaps, 0,
        "NonCollapsing refusal must NOT transiently clear s.doubt across a take/requeue gap ({doubt_gaps} observed)"
    );

    // Part B: >256 watched paths under `BoundedNonCollapsing` refusal must NEVER
    // transiently drain `s.dirty` across a take/requeue gap.
    let _ = feed.take();
    let watched: Vec<PathBuf> = (0..300)
        .map(|i| PathBuf::from(format!("w_{i:04}.md")))
        .collect();
    feed.note_dirty(watched.iter().map(PathBuf::as_path));
    assert!(feed.dirty_contains_for_test(Path::new("w_0000.md")));

    let stop_b = Arc::new(AtomicBool::new(false));
    let drained_dirty = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        let stop_r = Arc::clone(&stop_b);
        let feed_r = Arc::clone(&feed);
        let drain_hits = Arc::clone(&drained_dirty);
        let observer = scope.spawn(move || {
            while !stop_r.load(Ordering::Relaxed) {
                if !feed_r.dirty_contains_for_test(Path::new("w_0000.md")) {
                    drain_hits.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        for _ in 0..500 {
            let err = registry
                .apply_pending_and_lock_with_mode_checked_ref(
                    &root.0,
                    &cache,
                    &cache,
                    &feed,
                    Some(Duration::from_secs(2)),
                    crate::registry::ApplyMode::BoundedNonCollapsing,
                )
                .map(|_| ())
                .expect_err("BoundedNonCollapsing must refuse 300 > 256 watched paths");
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            if drained_dirty.load(Ordering::Relaxed) > 0 {
                break;
            }
        }
        stop_b.store(true, Ordering::Relaxed);
        observer.join().unwrap();
    });

    let dirty_gaps = drained_dirty.load(Ordering::Relaxed);
    eprintln!("pr743_r1_p1_1 dirty-drain gap: drained_dirty={dirty_gaps}");
    assert_eq!(
        dirty_gaps, 0,
        "BoundedNonCollapsing refusal must NOT transiently drain s.dirty across a take/requeue gap ({dirty_gaps} observed)"
    );
}

/// PR #743 R1 P1 #2 (`registry.rs:2372-2375`):
/// When `CommitPathsOutcome::Done` returns `Applied::Requeued(_)` alongside
/// `restore_unwatched_looked(looked)`, `feed.requeue_dirty(requeue_dirty)` must
/// NOT insert synthetic unwatched paths into `s.dirty` (which overflows
/// `DIRTY_CAP` into `RescanCause::Overflow` when live watcher events approach
/// `DIRTY_CAP`).
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
#[allow(clippy::too_many_lines)]
fn pr743_r1_p1_2_applied_requeued_must_not_requeue_synthetic_unwatched_paths() {
    let (_dir, root, registry) = setup();
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");

    feed.set_fail_adds_max_watches(true);
    let late = root.0.join("late");
    std::fs::create_dir(&late).unwrap();
    for i in 0..4 {
        std::fs::write(
            late.join(format!("u{i:02}.md")),
            format!("# U{i}\n\nbody\n"),
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(feed.incomplete_watch_count() >= 1);
    assert_eq!(
        feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(feed.has_unwatched_looked());

    // Queue 1 real watcher path + 4 synthetic unwatched paths.
    let _ = feed.take();
    feed.note_dirty([Path::new("plan.md")]);

    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.pause_in_feed_apply.lock().unwrap() = Some((root.0.clone(), arrived_tx, release_rx));

    let applied = thread::scope(|scope| {
        let h = scope.spawn(|| {
            registry
                .apply_pending_and_lock_with_mode_checked_ref(
                    &root.0,
                    &cache,
                    &cache,
                    &feed,
                    Some(Duration::from_secs(5)),
                    crate::registry::ApplyMode::BoundedNonCollapsing,
                )
                .map(|(_memo, applied, _cleanup)| applied)
        });

        // Exhaust all 4 unlocked apply attempts so attempt 3 hits the terminal
        // `CommitPathsOutcome::Done { applied: Applied::Requeued(_), requeue_dirty }`
        // arm without relying on wall-clock budget jitter.
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("apply_paths_unlocked_inner must park at pause_in_feed_apply");
        {
            let mut memo = cache.lock().unwrap();
            for i in 0..4 {
                let rel = PathBuf::from(format!("late/u{i:02}.md"));
                memo.overlay_leaf(&rel, model::leaf_digest(b"# Overlaid\n"))
                    .unwrap();
            }
        }
        // Re-arm for attempts 1..3 before releasing attempt 0.
        let mut next_release = release_tx;
        for attempt in 1..4 {
            let (arrived_tx, next_arrived) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            *registry.pause_in_feed_apply.lock().unwrap() =
                Some((root.0.clone(), arrived_tx, rel_rx));
            let _ = next_release.send(());
            next_arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("retry attempt must park at pause_in_feed_apply");
            {
                let mut memo = cache.lock().unwrap();
                for i in 0..4 {
                    let rel = PathBuf::from(format!("late/u{i:02}.md"));
                    memo.overlay_leaf(
                        &rel,
                        model::leaf_digest(format!("# Overlaid-{attempt}\n").as_bytes()),
                    )
                    .unwrap();
                }
            }
            next_release = rel_tx;
        }
        // Fill `s.dirty` to `DIRTY_CAP - 2` with live watcher paths (room for 1
        // watcher path, NO room for 4 synthetic unwatched paths).
        let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 2))
            .map(|i| PathBuf::from(format!("requeued_live_{i:04}.md")))
            .collect();
        feed.note_dirty(live.iter().map(PathBuf::as_path));
        let _ = next_release.send(());
        h.join().unwrap()
    })
    .expect("Done(Applied::Requeued) must return Ok");

    assert!(
        matches!(applied, Some(crate::feed::Applied::Requeued(_))),
        "expected Applied::Requeued(_), got {applied:?}"
    );
    assert!(
        !feed.in_doubt(),
        "Applied::Requeued must NOT requeue synthetic unwatched paths and overflow DIRTY_CAP into doubt"
    );
    assert!(
        feed.has_unwatched_looked(),
        "Applied::Requeued must restore unwatched.looked intact"
    );
    assert!(
        !feed.dirty_contains_for_test(Path::new("late/u00.md")),
        "Applied::Requeued must NOT leak synthetic unwatched path into s.dirty"
    );
}

/// Regression guard for PR #743 R2 P1 #2 (red on `5c41e69dd`):
/// When attempt 0 commits a partial batch and loops on
/// `CommitPathsOutcome::Done { applied: Applied::Requeued(_), requeue_dirty, .. }`,
/// `watcher_paths` MUST be narrowed to the paths still in `requeue_dirty`.
/// Otherwise a subsequent `PendingRollback` (Part A) or terminal
/// `CommitPathsOutcome::Retry` (Part B) re-queues already-applied watcher paths
/// into `s.dirty`, which can overflow `DIRTY_CAP` into `RescanCause::Overflow`
/// or breach `MAX_VOUCH_DIRTY_PATHS`.
#[test]
#[allow(clippy::too_many_lines)]
fn pr743_r2_p1_2_applied_requeued_retry_must_narrow_watcher_paths() {
    // Part A: PendingRollback on attempt 1 after attempt 0 committed 19 of 20
    // watched paths and returned Applied::Requeued(19).
    {
        let (_dir, root, registry) = setup();
        for i in 0..20 {
            std::fs::write(
                root.0.join(format!("w_{i:03}.md")),
                format!("# W{i} v0\n\nbody\n"),
            )
            .unwrap();
        }
        let ring = registry.ring(&root.0);
        let _ = ring.prime(&root, &registry).unwrap();
        if !registry.has_ordered_live_feed(&root.0) {
            return;
        }
        let cache = registry.domain_cache(&root.0);
        let feed = registry.live_feed(&root.0).expect("live feed");
        let _ = feed.take();

        let watched: Vec<PathBuf> = (0..20)
            .map(|i| PathBuf::from(format!("w_{i:03}.md")))
            .collect();
        for (i, rel) in watched.iter().enumerate() {
            std::fs::write(root.0.join(rel), format!("# W{i} v1\n\nbody\n")).unwrap();
        }
        assert_eq!(
            feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
            crate::feed::CookieOutcome::Seen
        );
        let _ = feed.take();
        feed.note_dirty(watched.iter().map(PathBuf::as_path));

        let (arrived0_tx, arrived0_rx) = std::sync::mpsc::channel();
        let (rel0_tx, rel0_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() =
            Some((root.0.clone(), arrived0_tx, rel0_rx));

        let err = thread::scope(|scope| {
            let h = scope.spawn(|| {
                registry
                    .apply_pending_and_lock_with_mode_checked_ref(
                        &root.0,
                        &cache,
                        &cache,
                        &feed,
                        Some(Duration::from_millis(300)),
                        crate::registry::ApplyMode::BoundedNonCollapsing,
                    )
                    .map(|_| ())
            });

            // Attempt 0: overlay ONLY w_019.md so w_000..w_018 commit (19 applied)
            // and only w_019.md remains in `requeue_dirty`.
            arrived0_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("attempt 0 must park");
            {
                let mut memo = cache.lock().unwrap();
                memo.overlay_leaf(Path::new("w_019.md"), model::leaf_digest(b"# Overlaid\n"))
                    .unwrap();
            }
            let (arrived1_tx, arrived1_rx) = std::sync::mpsc::channel();
            let (rel1_tx, rel1_rx) = std::sync::mpsc::channel();
            *registry.pause_in_feed_apply.lock().unwrap() =
                Some((root.0.clone(), arrived1_tx, rel1_rx));
            let _ = rel0_tx.send(());

            // Attempt 1: fill `s.dirty` to `DIRTY_CAP - 5` (room for 1 remaining
            // watcher path, NO room for all 20), then hold `cache` past the 300ms
            // budget so `fs::lock_within` times out and runs `PendingRollback::drop`.
            arrived1_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("attempt 1 must park");
            let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 5))
                .map(|i| PathBuf::from(format!("rollback_live_{i:04}.md")))
                .collect();
            feed.note_dirty(live.iter().map(PathBuf::as_path));
            let hold_cache = cache.lock().unwrap();
            let _ = rel1_tx.send(());
            let res = h.join().unwrap();
            drop(hold_cache);
            res
        })
        .expect_err("attempt 1 lock timeout must return WouldBlock via PendingRollback");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            !feed.in_doubt(),
            "PendingRollback after partial Applied::Requeued must NOT requeue already-applied watcher paths and overflow DIRTY_CAP"
        );
        assert!(
            !feed.dirty_contains_for_test(Path::new("w_000.md")),
            "already-applied watcher path w_000.md must NOT be requeued by PendingRollback"
        );
        assert!(
            feed.dirty_contains_for_test(Path::new("w_019.md")),
            "unapplied watcher path w_019.md MUST remain queued after PendingRollback"
        );
    }

    // Part B: terminal CommitPathsOutcome::Retry (retry exhaustion under
    // BoundedNonCollapsing) after attempt 0 committed 19 of 20 watched paths
    // and returned Applied::Requeued(19).
    {
        let (_dir, root, registry) = setup();
        for i in 0..20 {
            std::fs::write(
                root.0.join(format!("r_{i:03}.md")),
                format!("# R{i} v0\n\nbody\n"),
            )
            .unwrap();
        }
        let ring = registry.ring(&root.0);
        let _ = ring.prime(&root, &registry).unwrap();
        if !registry.has_ordered_live_feed(&root.0) {
            return;
        }
        let cache = registry.domain_cache(&root.0);
        let feed = registry.live_feed(&root.0).expect("live feed");
        let _ = feed.take();

        let watched: Vec<PathBuf> = (0..20)
            .map(|i| PathBuf::from(format!("r_{i:03}.md")))
            .collect();
        for (i, rel) in watched.iter().enumerate() {
            std::fs::write(root.0.join(rel), format!("# R{i} v1\n\nbody\n")).unwrap();
        }
        assert_eq!(
            feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
            crate::feed::CookieOutcome::Seen
        );
        let _ = feed.take();
        feed.note_dirty(watched.iter().map(PathBuf::as_path));

        let (arrived0_tx, arrived0_rx) = std::sync::mpsc::channel();
        let (rel0_tx, rel0_rx) = std::sync::mpsc::channel();
        *registry.pause_in_feed_apply.lock().unwrap() =
            Some((root.0.clone(), arrived0_tx, rel0_rx));

        let err = thread::scope(|scope| {
            let h = scope.spawn(|| {
                registry
                    .apply_pending_and_lock_with_mode_checked_ref(
                        &root.0,
                        &cache,
                        &cache,
                        &feed,
                        Some(Duration::from_secs(5)),
                        crate::registry::ApplyMode::BoundedNonCollapsing,
                    )
                    .map(|_| ())
            });

            // Attempt 0: overlay ONLY r_019.md -> Applied::Requeued(19), loops to attempt 1.
            arrived0_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("attempt 0 must park");
            {
                let mut memo = cache.lock().unwrap();
                memo.overlay_leaf(Path::new("r_019.md"), model::leaf_digest(b"# Overlaid\n"))
                    .unwrap();
            }
            let mut next_release = rel0_tx;

            // Attempts 1, 2, 3: bump concurrent membership so each returns
            // `CommitPathsOutcome::Retry`, exhausting retries on attempt 3.
            for _attempt in 1..4 {
                let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
                let (rel_tx, rel_rx) = std::sync::mpsc::channel();
                *registry.pause_in_feed_apply.lock().unwrap() =
                    Some((root.0.clone(), arrived_tx, rel_rx));
                let _ = next_release.send(());
                arrived_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("retry attempt must park");
                {
                    let mut memo = cache.lock().unwrap();
                    memo.note_concurrent_membership();
                }
                next_release = rel_tx;
            }

            // Fill `s.dirty` to `DIRTY_CAP - 5` before releasing final attempt 3.
            let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 5))
                .map(|i| PathBuf::from(format!("retry_live_{i:04}.md")))
                .collect();
            feed.note_dirty(live.iter().map(PathBuf::as_path));
            let _ = next_release.send(());
            h.join().unwrap()
        })
        .expect_err("exhausted Retry under BoundedNonCollapsing must return WouldBlock");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            !feed.in_doubt(),
            "terminal CommitPathsOutcome::Retry after partial Applied::Requeued must NOT requeue already-applied watcher paths and overflow DIRTY_CAP"
        );
        assert!(
            !feed.dirty_contains_for_test(Path::new("r_000.md")),
            "already-applied watcher path r_000.md must NOT be requeued by terminal Retry"
        );
        assert!(
            feed.dirty_contains_for_test(Path::new("r_019.md")),
            "unapplied watcher path r_019.md MUST remain queued after terminal Retry"
        );
    }
}

/// Regression guard for PR #749 R1 P1 (red on `ba5cd1417`):
/// Even when `unwatched.looked` is empty (every macOS workspace and every
/// fully-watched Linux workspace), terminal `Done(Applied::Requeued(_))` must
/// unconditionally filter `requeue_dirty` to `watcher_paths`. Otherwise
/// prefix-expanded paths under a `removed_prefix` are requeued into `s.dirty`
/// alongside `requeue_prefixes`, overflowing `DIRTY_CAP` into `RescanCause::Overflow`
/// even under `ApplyMode::NonCollapsing`.
#[test]
#[allow(clippy::too_many_lines)]
fn pr749_r1_p1_unconditional_filter_excludes_prefix_expanded_paths_when_looked_empty() {
    let (_dir, root, registry) = setup();
    let dir = root.0.join("dir");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..20 {
        std::fs::write(
            dir.join(format!("p_{i:02}.md")),
            format!("# P{i} v0\n\nbody\n"),
        )
        .unwrap();
    }
    let ring = registry.ring(&root.0);
    let _ = ring.prime(&root, &registry).unwrap();
    if !registry.has_ordered_live_feed(&root.0) {
        return;
    }
    let cache = registry.domain_cache(&root.0);
    let feed = registry.live_feed(&root.0).expect("live feed");
    assert_eq!(
        feed.cookie_barrier(&root.0, DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    let _ = feed.take();
    assert!(!feed.has_unwatched_looked());

    // Queue ONLY a removed prefix `dir` (zero watcher_paths in `s.dirty`).
    feed.requeue_pending(crate::feed::Pending::Updates {
        paths: Vec::new(),
        removed_prefixes: vec![PathBuf::from("dir")],
    });

    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.pause_in_feed_apply.lock().unwrap() = Some((root.0.clone(), arrived_tx, release_rx));

    let applied = thread::scope(|scope| {
        let h = scope.spawn(|| {
            registry
                .apply_pending_and_lock_with_mode_checked_ref(
                    &root.0,
                    &cache,
                    &cache,
                    &feed,
                    Some(Duration::from_secs(5)),
                    crate::registry::ApplyMode::NonCollapsing,
                )
                .map(|(_memo, applied, _cleanup)| applied)
        });

        // Overlay all 20 prefix-expanded paths on attempts 0..3 so attempt 3
        // hits terminal `Done(Applied::Requeued(0))` with 20 prefix-expanded
        // paths in `requeue_dirty` and `["dir"]` in `requeue_prefixes`.
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("attempt 0 must park");
        {
            let mut memo = cache.lock().unwrap();
            for i in 0..20 {
                let rel = PathBuf::from(format!("dir/p_{i:02}.md"));
                memo.overlay_leaf(&rel, model::leaf_digest(b"# Overlaid-0\n"))
                    .unwrap();
            }
        }
        let mut next_release = release_tx;
        for attempt in 1..4 {
            let (arrived_tx, next_arrived) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            *registry.pause_in_feed_apply.lock().unwrap() =
                Some((root.0.clone(), arrived_tx, rel_rx));
            let _ = next_release.send(());
            next_arrived
                .recv_timeout(Duration::from_secs(5))
                .expect("retry attempt must park");
            {
                let mut memo = cache.lock().unwrap();
                for i in 0..20 {
                    let rel = PathBuf::from(format!("dir/p_{i:02}.md"));
                    memo.overlay_leaf(
                        &rel,
                        model::leaf_digest(format!("# Overlaid-{attempt}\n").as_bytes()),
                    )
                    .unwrap();
                }
            }
            next_release = rel_tx;
        }
        // Fill `s.dirty` to `DIRTY_CAP - 5`: room for 1 `requeue_prefixes`
        // entry (`dir`), NO room for 20 expanded paths.
        let live: Vec<PathBuf> = (0..(crate::feed::DIRTY_CAP - 5))
            .map(|i| PathBuf::from(format!("pfx_live_{i:04}.md")))
            .collect();
        feed.note_dirty(live.iter().map(PathBuf::as_path));
        let _ = next_release.send(());
        h.join().unwrap()
    })
    .expect("terminal Done(Applied::Requeued) must return Ok");

    assert!(
        matches!(applied, Some(crate::feed::Applied::Requeued(_))),
        "expected Applied::Requeued(_), got {applied:?}"
    );
    assert!(
        !feed.in_doubt(),
        "terminal Done(Applied::Requeued) with empty looked must NOT requeue prefix-expanded paths and overflow DIRTY_CAP"
    );
    assert!(
        !feed.dirty_contains_for_test(Path::new("dir/p_00.md")),
        "prefix-expanded path dir/p_00.md must NOT be requeued into s.dirty alongside requeue_prefixes"
    );
}
