//! End-to-end daemon gate for `secondary:` prefixes declared in
//! `meridian/domain.md`: warm build, incremental update when `meridian/domain.md`
//! toggles `secondary:`, wire `links`, `pins`, `walk`, and `sql` (`link`,
//! `frontmatter_link`, `backlink`, `lock`, `record`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use registry::{Config, RunningServer};
use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

#[allow(clippy::duration_suboptimal_units)]
fn test_config(tmp: &TempDir) -> Config {
    let forever = Duration::from_secs(365 * 24 * 60 * 60);
    let dir = tmp.path().join("registry");
    let mut config = Config::for_cache_root(tmp.path().join("cache"));
    config.socket_path = dir.join("daemon.sock");
    config.state_path = dir.join("state.json");
    config.idle_threshold = forever;
    config.reap_interval = forever;
    config.prewarm_interval = forever;
    config.prewarm_quiet_max = forever;
    config.idle_exit = None;
    config.drain_cold_builds = Duration::from_secs(30);
    config
}

struct Conn {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Conn {
    fn open(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        Conn {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }

    fn call(&mut self, request: &Value) -> Value {
        common::honour_retry(|| {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            self.writer.flush().unwrap();
            let mut response = String::new();
            self.reader.read_line(&mut response).unwrap();
            serde_json::from_str(&response).unwrap()
        })
    }

    fn hello_v3(&mut self, workspace: &Path) -> Value {
        self.call(&json!({
            "op": "hello", "proto": 1, "contract": "v3",
            "workspace": workspace.to_str().unwrap(),
        }))
    }
}

fn write(ws: &Path, rel: &str, body: &str) {
    let p = ws.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

#[test]
#[allow(clippy::too_many_lines)]
fn daemon_honors_secondary_prefix_across_links_pins_walk_and_sql() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();

    let active_body = "---\ntype: agent\nstatus: In Progress\n---\n# Card\n\nLive bytes. ^n1\n";
    let older_body = "---\ntype: agent\nstatus: Done\n---\n# Card\n\nOlder bytes. ^n1\n";
    let active_doc = model::build(active_body.to_owned(), syntax::parse(active_body));
    let target = model::resolve(&active_doc, &model::Ref::anchor("n1".to_owned()).unwrap())
        .expect("anchor resolves");
    let active_fp = model::fingerprint::fingerprint_span(
        &active_doc,
        &target.span,
        model::fingerprint::removals_slice(&active_doc),
    )
    .expect("non-empty span")
    .into_string();

    let mut lock_file = lock::Lock::new();
    lock_file.upsert_pin(lock::PinEntry::new(
        "a1b2c3d4",
        "0123456789abcdef0123456789abcdef01234567",
        lock::Selector::Path(vec!["^n1".to_owned()]),
        &active_fp,
    ));
    let sibling_body = format!(
        "---\ntype: memo\n---\n# Sibling\n\nSee [[a1b2c3d4]].\n\n{}\n",
        lock::render(&lock_file)
    );

    write(&ws, "live/a1b2c3d4/a1b2c3d4.md", active_body);
    write(&ws, "past/a1/a1b2c3d4/a1b2c3d4.md", older_body);
    write(&ws, "past/a1/a1b2c3d4/note.md", &sibling_body);
    write(
        &ws,
        "tasks/t1.md",
        "---\ntype: task\nowner: \"[[a1b2c3d4]]\"\n---\n# T1\n\nRef [[a1b2c3d4]].\n",
    );
    write(
        &ws,
        "meridian/domain.md",
        "---\nversion: 2\n---\n# Domain\n",
    );

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let mut conn = Conn::open(server.socket_path());
    let hello = conn.hello_v3(&ws);
    assert!(hello["ok"].as_bool().unwrap(), "hello: {hello}");

    // Without `secondary:`, sibling's pin hits the older copy and colors red,
    // and SQL `link.candidates` reports both copies.
    let pins_before = conn.call(&json!({ "op": "pins" }));
    assert!(pins_before["ok"].as_bool().unwrap(), "pins: {pins_before}");
    let pin_rows = pins_before["body"]["pins"].as_array().unwrap();
    assert_eq!(pin_rows.len(), 1);
    assert_eq!(pin_rows[0]["color"], "red");

    let sql_before = conn.call(&json!({
        "op": "sql",
        "query": "SELECT dest_path, candidates::VARCHAR FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
    }));
    assert!(sql_before["ok"].as_bool().unwrap(), "sql: {sql_before}");
    assert_eq!(
        sql_before["body"]["rows"][0][0],
        "past/a1/a1b2c3d4/a1b2c3d4.md"
    );
    assert!(!sql_before["body"]["rows"][0][1].is_null());

    // Edit `meridian/domain.md` live to declare `secondary: ["past/"]`.
    write(
        &ws,
        "meridian/domain.md",
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    );

    // Warm incremental update: `pins`, `walk`, `links`, and `sql` all switch to
    // the live copy unambiguously.
    let pins_after = conn.call(&json!({ "op": "pins" }));
    assert!(pins_after["ok"].as_bool().unwrap(), "pins: {pins_after}");
    let pin_rows = pins_after["body"]["pins"].as_array().unwrap();
    assert_eq!(pin_rows.len(), 1);
    assert_eq!(pin_rows[0]["color"], "green");

    let walk_after = conn.call(&json!({
        "op": "walk",
        "path": "past/a1/a1b2c3d4/note.md"
    }));
    assert!(walk_after["ok"].as_bool().unwrap(), "walk: {walk_after}");
    assert_eq!(walk_after["body"]["entries"][0]["color"], "green");

    let links_after = conn.call(&json!({
        "op": "links",
        "path": "past/a1/a1b2c3d4/note.md"
    }));
    assert!(links_after["ok"].as_bool().unwrap(), "links: {links_after}");
    assert!(
        links_after["body"]["files"]["past/a1/a1b2c3d4/note.md"]["resolved"]["live/a1b2c3d4/a1b2c3d4.md"]
            .is_number(),
        "links resolved to live copy: {links_after}"
    );

    let sql_after = conn.call(&json!({
        "op": "sql",
        "query": "SELECT dest_path, candidates::VARCHAR FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
    }));
    assert!(sql_after["ok"].as_bool().unwrap(), "sql: {sql_after}");
    assert_eq!(sql_after["body"]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");
    assert!(sql_after["body"]["rows"][0][1].is_null());

    let fm_after = conn.call(&json!({
        "op": "sql",
        "query": "SELECT dest_path, candidates::VARCHAR FROM frontmatter_link WHERE src_path='tasks/t1.md'"
    }));
    assert!(fm_after["ok"].as_bool().unwrap(), "fm sql: {fm_after}");
    assert_eq!(fm_after["body"]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");
    assert!(fm_after["body"]["rows"][0][1].is_null());

    let lock_after = conn.call(&json!({
        "op": "sql",
        "query": "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'"
    }));
    assert!(
        lock_after["ok"].as_bool().unwrap(),
        "lock sql: {lock_after}"
    );
    assert_eq!(
        lock_after["body"]["rows"][0][0],
        "live/a1b2c3d4/a1b2c3d4.md"
    );

    let records = conn.call(&json!({
        "op": "sql",
        "query": "SELECT path, status FROM record WHERE type='agent' ORDER BY path"
    }));
    assert!(records["ok"].as_bool().unwrap(), "record sql: {records}");
    assert_eq!(
        records["body"]["rows"],
        json!([
            ["live/a1b2c3d4/a1b2c3d4.md", "In Progress"],
            ["past/a1/a1b2c3d4/a1b2c3d4.md", "Done"],
        ])
    );

    drop(conn);
    drop(server);
}

#[test]
fn sql_worktree_invalidates_when_worktree_newly_adds_domain_md_with_secondary() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let wt = tmp.path().join("wt");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&wt).unwrap();

    let active_body = "---\ntype: agent\nstatus: In Progress\n---\n# Card\n\nLive bytes. ^n1\n";
    let older_body = "---\ntype: agent\nstatus: Done\n---\n# Card\n\nOlder bytes. ^n1\n";
    let active_doc = model::build(active_body.to_owned(), syntax::parse(active_body));
    let target = model::resolve(&active_doc, &model::Ref::anchor("n1".to_owned()).unwrap())
        .expect("anchor resolves");
    let active_fp = model::fingerprint::fingerprint_span(
        &active_doc,
        &target.span,
        model::fingerprint::removals_slice(&active_doc),
    )
    .expect("non-empty span")
    .into_string();

    let mut lock_file = lock::Lock::new();
    lock_file.upsert_pin(lock::PinEntry::new(
        "a1b2c3d4",
        "0123456789abcdef0123456789abcdef01234567",
        lock::Selector::Path(vec!["^n1".to_owned()]),
        &active_fp,
    ));
    let sibling_body = format!(
        "---\ntype: memo\n---\n# Sibling\n\nSee [[a1b2c3d4]].\n\n{}\n",
        lock::render(&lock_file)
    );
    let task_body = "---\ntype: task\nowner: \"[[a1b2c3d4]]\"\n---\n# T1\n\nRef [[a1b2c3d4]].\n";

    // Both `ws` and `wt` hold the duplicate pages, while `ws` has NO
    // `meridian/domain.md` at all.
    for root in [&ws, &wt] {
        write(root, "live/a1b2c3d4/a1b2c3d4.md", active_body);
        write(root, "past/a1/a1b2c3d4/a1b2c3d4.md", older_body);
        write(root, "past/a1/a1b2c3d4/note.md", &sibling_body);
        write(root, "tasks/t1.md", task_body);
    }
    // `wt` newly introduces `meridian/domain.md` declaring `secondary: ["past/"]`.
    write(
        &wt,
        "meridian/domain.md",
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    );

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let mut conn = Conn::open(server.socket_path());
    let hello = conn.hello_v3(&ws);
    assert!(hello["ok"].as_bool().unwrap(), "hello: {hello}");

    // Warm base workspace `ws` without `meridian/domain.md`.
    let base_sql = conn.call(&json!({
        "op": "sql",
        "query": "SELECT dest_path, candidates::VARCHAR FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
    }));
    assert!(base_sql["ok"].as_bool().unwrap(), "base sql: {base_sql}");
    assert_eq!(
        base_sql["body"]["rows"][0][0],
        "past/a1/a1b2c3d4/a1b2c3d4.md"
    );
    assert!(!base_sql["body"]["rows"][0][1].is_null());

    // Query `sql_worktree` on `wt`: unchanged pages must be reprojected under
    // the new `secondary: ["past/"]` rule across link, frontmatter_link, lock,
    // and backlink.
    let wt_res = conn.call(&json!({
        "op": "sql_worktree",
        "worktree": wt.to_str().unwrap(),
        "queries": [
            "SELECT dest_path, candidates::VARCHAR FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'",
            "SELECT dest_path, candidates::VARCHAR FROM frontmatter_link WHERE src_path='tasks/t1.md'",
            "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'",
            "SELECT path FROM backlink WHERE src_path='past/a1/a1b2c3d4/note.md'"
        ]
    }));
    assert!(wt_res["ok"].as_bool().unwrap(), "sql_worktree: {wt_res}");
    let answers = wt_res["body"]["answers"].as_array().unwrap();
    assert_eq!(answers[0]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");
    assert!(
        answers[0]["rows"][0][1].is_null(),
        "link candidates must be NULL: {}",
        answers[0]
    );
    assert_eq!(answers[1]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");
    assert!(
        answers[1]["rows"][0][1].is_null(),
        "frontmatter_link candidates must be NULL: {}",
        answers[1]
    );
    assert_eq!(answers[2]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");
    assert_eq!(answers[3]["rows"][0][0], "live/a1b2c3d4/a1b2c3d4.md");

    drop(conn);
    drop(server);
}
