//! A daemon wire write door waits for the workspace write flock
//! ([`wire_serve::write::DOOR_FLOCK_WAIT`]): a holder that lets go inside the
//! wait costs the caller latency, and one that does not is refused with the
//! frame a contended flock always answered with.

use super::*;
use serde_json::json;

const PLAN: &str = "# Goals\n\nship by August\n";

fn setup() -> (tempfile::TempDir, fs::WorkspaceRoot, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("plan.md"), PLAN).unwrap();
    std::fs::write(root.join("notes.md"), "# Notes\n").unwrap();
    let mut config = Config::for_cache_root(dir.path().join("cache"));
    config.socket_path = dir.path().join("daemon.sock");
    config.state_path = dir.path().join("state.json");
    let registry = in_process_registry(&config).unwrap();
    let root = fs::WorkspaceRoot(std::fs::canonicalize(root).unwrap());
    registry.register(&root.0);
    (dir, root, registry)
}

fn op(request: &Value) -> Op {
    wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap()
}

fn splice() -> Op {
    op(
        &json!({"op": "splice", "force": true, "path": "plan.md", "edits": [{
            "target": {"hpath": [{"h": "Goals"}]},
            "edit": {"match": {"old": "ship by August", "new": "ship by September"}},
        }]}),
    )
}

/// Another writer holds the flock for a moment, as a door's critical section
/// or a detect cycle does. The splice lands once the holder lets go, and
/// while it waits a read on the same root is served: the wait holds no lock
/// a reader takes.
///
/// *Mutation:* hand the wire doors a zero `flock_wait` — the splice is
/// refused `workspace_busy` while the holder still holds.
#[test]
fn a_splice_waits_out_a_held_flock_and_a_read_is_served_beside_it() {
    let (_dir, root, registry) = setup();
    let held = fs::WriteLock::acquire(&root).expect("the holder takes the flock");
    thread::scope(|scope| {
        let door = scope.spawn(|| {
            dispatch_read(
                &registry,
                Some(&root.0),
                &mut None,
                Some(1),
                splice(),
                true,
                None,
            )
        });
        thread::sleep(Duration::from_millis(300));
        assert!(
            !door.is_finished(),
            "the door answered while the flock was still held"
        );
        let read = dispatch_read(
            &registry,
            Some(&root.0),
            &mut None,
            Some(2),
            op(&json!({"op": "cat", "path": "notes.md"})),
            true,
            None,
        );
        assert!(read.is_ok(), "a read beside a waiting writer: {read:?}");
        assert!(
            !door.is_finished(),
            "the read was served while the writer still waited"
        );
        drop(held);
        let landed = door.join().unwrap();
        assert!(landed.is_ok(), "the door refused: {landed:?}");
    });
    assert_eq!(
        std::fs::read_to_string(root.0.join("plan.md")).unwrap(),
        "# Goals\n\nship by September\n"
    );
}

/// A flock held past the wait: the refusal is the frame a contended flock
/// always answered with, and no byte moved.
#[test]
fn a_flock_held_past_the_wait_refuses_workspace_busy_and_writes_nothing() {
    let (_dir, root, registry) = setup();
    let _held = fs::WriteLock::acquire(&root).expect("the holder takes the flock");
    let started = Instant::now();
    let refused = dispatch_read(
        &registry,
        Some(&root.0),
        &mut None,
        Some(1),
        splice(),
        true,
        None,
    )
    .expect_err("a flock held past the wait refuses");
    assert!(
        started.elapsed() >= wire_serve::write::DOOR_FLOCK_WAIT,
        "the door waited its whole budget first: {:?}",
        started.elapsed()
    );
    assert_eq!(refused.code, wire::ErrorCode::WorkspaceBusy);
    assert_eq!(refused.recovery, wire::Recovery::Retry);
    assert_eq!(
        refused.message.as_deref(),
        Some("another meridian writer holds .meridian/write.lock — transient; retry")
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("plan.md")).unwrap(),
        PLAN
    );
}
