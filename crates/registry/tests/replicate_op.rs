//! E2E gates for `replicate` — a peer desk's committed bytes over the wire
//! (`docs/wire-contract.md` § A.14).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use registry::{Config, TestServer};
use serde_json::{Value, json};

mod common;

#[allow(clippy::duration_suboptimal_units)]
fn test_config(root: &Path) -> Config {
    let forever = Duration::from_secs(365 * 24 * 60 * 60);
    let mut config = Config::for_cache_root(root.join("cache"));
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
    fn open(socket: &Path, ws: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut conn = Conn {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        };
        let hi = conn.call(&json!({
            "op": "hello", "proto": 1, "contract": "v3", "workspace": ws.to_str().unwrap(),
        }));
        assert_eq!(hi["ok"], json!(true), "{hi}");
        assert!(
            hi["body"]["caps"]
                .as_array()
                .unwrap()
                .contains(&json!("replicate")),
            "{hi}"
        );
        conn
    }

    fn call(&mut self, request: &Value) -> Value {
        common::honour_retry(|| {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            self.next_frame()
        })
    }

    fn next_frame(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("frame {line:?}: {e}"))
    }
}

const TARGET: &str = "# Roster\n\n## Charter\n^charter\n\nPurpose: one unit.\n";
const CARD: &str = "---\ntype: agent\n---\n# Memo\n\nborn\n";
const PATH: &str = "agents/ab/ab.md";

/// Two desks: the one that commits, and the peer that receives its bytes.
struct Desks {
    daemon: TestServer,
    source: PathBuf,
    peer: PathBuf,
}

fn desks() -> Desks {
    let daemon = TestServer::idle().unwrap();
    let desk = |name: &str| {
        let ws = daemon.path().join(name);
        fs::create_dir_all(ws.join("agents/ab")).unwrap();
        fs::write(ws.join("roster.md"), TARGET).unwrap();
        fs::write(ws.join(PATH), CARD).unwrap();
        ws
    };
    let (source, peer) = (desk("source"), desk("peer"));
    // A pin row carries the target's git blob.
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(init.success());
    daemon.ensure_live(test_config).unwrap();
    Desks {
        daemon,
        source,
        peer,
    }
}

impl Desks {
    fn conn(&self, ws: &Path) -> Conn {
        Conn::open(&self.daemon.socket_path(), ws)
    }

    /// Pin the roster on the source desk: the bytes its engine minted, with
    /// the revs its commit went between.
    fn minted(&self) -> (String, String, String) {
        let mut conn = self.conn(&self.source);
        let before = file_rev(&mut conn);
        let read = conn.call(&json!({
            "op": "read", "path": "roster.md",
            "sections": [{"hpath": [{"h": "Roster"}, {"h": "Charter"}]}],
        }));
        let proof = find(&read, "fingerprint", "fp1.").expect("a section read serves the proof");
        let pinned = conn.call(&json!({
            "op": "splice", "path": PATH, "actor": "ab",
            "pin": {"target": "roster.md", "selector": {"hpath": [{"h": "Roster"}, {"h": "Charter"}]},
                    "fingerprint": proof},
        }));
        assert_eq!(pinned["ok"], json!(true), "{pinned}");
        let body = fs::read_to_string(self.source.join(PATH)).unwrap();
        assert!(body.contains("```meridian-lock"), "{body}");
        let after = file_rev(&mut conn);
        (body, before, after)
    }

    fn peer_bytes(&self) -> String {
        fs::read_to_string(self.peer.join(PATH)).unwrap()
    }
}

/// The first string under `key`, at any depth, that starts with `prefix`.
fn find(value: &Value, key: &str, prefix: &str) -> Option<String> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| s.starts_with(prefix))
            .map(ToOwned::to_owned)
            .or_else(|| map.values().find_map(|v| find(v, key, prefix))),
        Value::Array(items) => items.iter().find_map(|v| find(v, key, prefix)),
        _ => None,
    }
}

fn file_rev(conn: &mut Conn) -> String {
    let toc = conn.call(&json!({"op": "toc", "path": PATH}));
    toc["body"]["file_rev"]
        .as_str()
        .unwrap_or_else(|| panic!("{toc}"))
        .to_owned()
}

fn replicate(body: &str, rev: &str, parent: &str) -> Value {
    json!({
        "op": "replicate", "path": PATH, "body": body, "rev": rev, "if_file_rev": parent,
        "actor": "recordpush@peer", "now": "2026-12-25T13:00:00Z",
    })
}

#[test]
fn a_peers_minted_bytes_land_and_no_other_door_takes_them() {
    let desks = desks();
    let (body, parent, rev) = desks.minted();
    let mut conn = desks.conn(&desks.peer);
    let mut sub = desks.conn(&desks.peer);
    assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));

    let spliced = conn.call(&json!({
        "op": "splice", "path": PATH, "actor": "recordpush@peer",
        "edits": [{"target": {"hpath": []}, "edit": {"put": {"at": "all", "text": body}},
                   "if_node_rev": parent}],
    }));
    assert_eq!(spliced["error"]["code"], json!("bad_request"), "{spliced}");
    let born = conn.call(&json!({"op": "create", "path": "agents/cd/cd.md", "body": body}));
    assert_eq!(born["error"]["code"], json!("bad_request"), "{born}");
    assert_eq!(desks.peer_bytes(), CARD);

    let landed = conn.call(&replicate(&body, &rev, &parent));
    assert_eq!(landed["ok"], json!(true), "{landed}");
    assert_eq!(landed["body"]["file_rev_before"], json!(parent));
    assert_eq!(landed["body"]["file_rev_after"], json!(rev));
    assert_eq!(desks.peer_bytes(), body);

    let frame = sub.next_frame();
    assert_eq!(frame["replicated"], json!(true), "{frame}");
    assert_eq!(frame["delta"]["actor"], json!("recordpush@peer"));
    assert_eq!(frame["delta"]["seq"], landed["body"]["seq"]);
    assert_eq!(frame["delta"]["files"][0]["file_rev_after"], json!(rev));

    let pins = conn.call(&json!({"op": "pins"}));
    assert_eq!(pins["body"]["pins"][0]["holder"], json!(PATH), "{pins}");
    assert_eq!(pins["body"]["pins"][0]["color"], json!("green"), "{pins}");

    let own = conn.call(&json!({
        "op": "create", "path": "own.md", "body": "# Own\n",
    }));
    assert_eq!(own["ok"], json!(true), "{own}");
    let frame = sub.next_frame();
    assert_eq!(frame["delta"]["files"][0]["path"], json!("own.md"));
    assert!(frame.get("replicated").is_none(), "{frame}");
}

#[test]
fn a_birth_lands_once_and_never_over_a_standing_file() {
    let desks = desks();
    let (body, _, rev) = desks.minted();
    let mut conn = desks.conn(&desks.peer);
    let birth = |path: &str| json!({"op": "replicate", "path": path, "body": body, "rev": rev, "if_absent": true});

    let born = conn.call(&birth("agents/new/new.md"));
    assert_eq!(born["ok"], json!(true), "{born}");
    assert!(born["body"].get("file_rev_before").is_none(), "{born}");
    assert_eq!(
        fs::read_to_string(desks.peer.join("agents/new/new.md")).unwrap(),
        body
    );

    let over = conn.call(&birth(PATH));
    assert_eq!(over["error"]["code"], json!("cas_mismatch"), "{over}");
    assert_eq!(desks.peer_bytes(), CARD);
}

#[test]
fn a_local_edit_since_the_premise_stands() {
    let desks = desks();
    let (body, parent, rev) = desks.minted();
    let mut conn = desks.conn(&desks.peer);
    let edited = format!("{CARD}\nan edit made on the peer\n");
    fs::write(desks.peer.join(PATH), &edited).unwrap();

    let refused = conn.call(&replicate(&body, &rev, &parent));
    assert_eq!(refused["error"]["code"], json!("cas_mismatch"), "{refused}");
    assert_eq!(refused["error"]["expected"], json!(parent));
    assert_eq!(desks.peer_bytes(), edited);
}

#[test]
fn bytes_that_already_stand_make_no_delta() {
    let desks = desks();
    let (body, parent, rev) = desks.minted();
    let mut conn = desks.conn(&desks.peer);
    assert_eq!(
        conn.call(&replicate(&body, &rev, &parent))["ok"],
        json!(true)
    );

    let again = conn.call(&replicate(&body, &rev, &rev));
    assert_eq!(again["ok"], json!(true), "{again}");
    assert!(again["body"].get("seq").is_none(), "{again}");
    assert_eq!(
        again["body"]["fingerprint_before"],
        again["body"]["fingerprint_after"]
    );

    let late = conn.call(&replicate(&body, &rev, &parent));
    assert_eq!(late["error"]["code"], json!("cas_mismatch"), "{late}");
    assert_eq!(
        late["error"]["actual"],
        json!(rev),
        "landed already: {late}"
    );
}

#[test]
fn a_cut_body_a_missing_premise_and_two_premises_refuse() {
    let desks = desks();
    let (body, parent, rev) = desks.minted();
    let mut conn = desks.conn(&desks.peer);
    let cut = &body[..body.len() - 4];
    let mut none = replicate(&body, &rev, &parent);
    none.as_object_mut().unwrap().remove("if_file_rev");
    let mut both = replicate(&body, &rev, &parent);
    both["if_absent"] = json!(true);
    for (request, code) in [
        (replicate(cut, &rev, &parent), "bad_request"),
        (none, "guard_required"),
        (both, "bad_request"),
        (
            json!({
                "op": "replicate", "path": "agents/missing/missing.md",
                "body": body, "rev": rev, "if_file_rev": parent,
            }),
            "file_not_found",
        ),
        (
            json!({
                "op": "replicate", "path": ".git/config",
                "body": body, "rev": rev, "if_absent": true,
            }),
            "bad_path",
        ),
    ] {
        let refused = conn.call(&request);
        assert_eq!(refused["error"]["code"], json!(code), "{refused}");
    }
    assert_eq!(desks.peer_bytes(), CARD);
}

#[test]
fn v2_session_neither_advertises_nor_accepts_replicate() {
    let desks = desks();
    let (body, parent, rev) = desks.minted();
    let stream = UnixStream::connect(desks.daemon.socket_path()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut v2 = Conn {
        writer: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
    };
    let hi = v2.call(&json!({
        "op": "hello", "proto": 1, "contract": "v2", "workspace": desks.peer.to_str().unwrap(),
    }));
    assert_eq!(hi["ok"], json!(true), "{hi}");
    assert!(
        !hi["body"]["caps"]
            .as_array()
            .unwrap()
            .contains(&json!("replicate")),
        "v2 hello must not advertise replicate: {hi}"
    );
    let refused = v2.call(&replicate(&body, &rev, &parent));
    assert_eq!(refused["error"]["code"], json!("unknown_op"), "{refused}");
    assert_eq!(desks.peer_bytes(), CARD);
}
