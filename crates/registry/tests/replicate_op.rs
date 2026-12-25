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
        assert!(
            hi["body"]["caps"]
                .as_array()
                .unwrap()
                .contains(&json!("replicate.batch")),
            "v3 hello must advertise replicate.batch: {hi}"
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

fn body_rev(body: &str) -> String {
    model::build(body.to_owned(), syntax::parse(body))
        .root
        .node_rev
        .0
}

#[test]
fn batch_mixed_edits_and_births_lands_atomically_with_one_delta() {
    let desks = desks();
    let (body_a, parent_a, rev_a) = desks.minted();
    let path_b = "agents/new/born.md";
    let body_b = "---\ntype: agent\n---\n# Born\n\nvia batch\n";
    let rev_b = body_rev(body_b);
    let path_c = "roster.md";
    let parent_c = body_rev(TARGET);
    let body_c = format!("{TARGET}\nupdated on peer\n");
    let rev_c = body_rev(&body_c);

    let mut conn = desks.conn(&desks.peer);
    let mut sub = desks.conn(&desks.peer);
    assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));

    let landed = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            {"path": path_b, "body": body_b, "rev": rev_b, "if_absent": true},
            {"path": path_c, "body": body_c, "rev": rev_c, "if_file_rev": parent_c},
        ],
        "actor": "recordpush@peer",
        "now": "2026-12-25T13:00:00Z",
    }));
    assert_eq!(landed["ok"], json!(true), "{landed}");
    assert!(landed["body"]["seq"].is_u64(), "{landed}");
    let files = landed["body"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{landed}");
    assert_eq!(files[0]["path"], json!(PATH));
    assert_eq!(files[0]["file_rev_before"], json!(parent_a));
    assert_eq!(files[0]["file_rev_after"], json!(rev_a));
    assert_eq!(files[1]["path"], json!(path_b));
    assert!(files[1].get("file_rev_before").is_none(), "{landed}");
    assert_eq!(files[1]["file_rev_after"], json!(rev_b));
    assert_eq!(files[2]["path"], json!(path_c));
    assert_eq!(files[2]["file_rev_before"], json!(parent_c));
    assert_eq!(files[2]["file_rev_after"], json!(rev_c));

    let frame = sub.next_frame();
    assert_eq!(frame["replicated"], json!(true), "{frame}");
    assert_eq!(frame["delta"]["seq"], landed["body"]["seq"]);
    assert_eq!(frame["delta"]["actor"], json!("recordpush@peer"));
    let delta_paths: Vec<&str> = frame["delta"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(delta_paths, vec![PATH, path_b, path_c]);

    assert_eq!(desks.peer_bytes(), body_a);
    assert_eq!(fs::read_to_string(desks.peer.join(path_b)).unwrap(), body_b);
    assert_eq!(fs::read_to_string(desks.peer.join(path_c)).unwrap(), body_c);
}

#[test]
fn batch_lost_answer_resend_reports_every_member_state_in_cas_mismatch() {
    let desks = desks();
    let (body_a, parent_a, rev_a) = desks.minted();
    let path_b = "agents/new/born.md";
    let body_b = "# Born\n\nvia batch\n";
    let rev_b = body_rev(body_b);
    let path_c = "roster.md";
    let parent_c = body_rev(TARGET);
    let body_c = format!("{TARGET}\nmore\n");
    let rev_c = body_rev(&body_c);

    let batch = json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            {"path": path_b, "body": body_b, "rev": rev_b, "if_absent": true},
            {"path": path_c, "body": body_c, "rev": rev_c, "if_file_rev": parent_c},
        ],
    });
    let mut conn = desks.conn(&desks.peer);
    assert_eq!(conn.call(&batch)["ok"], json!(true));

    // Lost-answer resend: every member already stands at its target rev.
    let resend = conn.call(&batch);
    assert_eq!(resend["error"]["code"], json!("cas_mismatch"), "{resend}");
    assert_eq!(resend["error"]["path"], json!(PATH), "{resend}");
    assert_eq!(resend["error"]["expected"], json!(parent_a), "{resend}");
    assert_eq!(resend["error"]["actual"], json!(rev_a), "{resend}");
    let members = resend["error"]["files"].as_array().expect("error.files");
    assert_eq!(members.len(), 3, "{resend}");
    assert_eq!(
        members[0],
        json!({"path": PATH, "expected": parent_a, "actual": rev_a})
    );
    assert_eq!(
        members[1],
        json!({"path": path_b, "expected": wire::ABSENT_REV, "actual": rev_b})
    );
    assert_eq!(
        members[2],
        json!({"path": path_c, "expected": parent_c, "actual": rev_c})
    );

    // Partial drift: member 0 landed (stale premise -> actual == rev), member 1
    // still absent (retryable -> actual == expected), member 2 diverged locally.
    let path_d = "agents/new/still-absent.md";
    let body_d = "# Still absent\n";
    let rev_d = body_rev(body_d);
    let diverged = format!("{body_c}\nlocal edit\n");
    let diverged_rev = body_rev(&diverged);
    fs::write(desks.peer.join(path_c), &diverged).unwrap();
    let partial = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            {"path": path_d, "body": body_d, "rev": rev_d, "if_absent": true},
            {"path": path_c, "body": body_c, "rev": rev_c, "if_file_rev": parent_c},
        ],
    }));
    assert_eq!(partial["error"]["code"], json!("cas_mismatch"), "{partial}");
    let members = partial["error"]["files"].as_array().expect("error.files");
    assert_eq!(members.len(), 3, "{partial}");
    assert_eq!(members[0]["actual"], json!(rev_a));
    assert_eq!(members[1]["expected"], json!(wire::ABSENT_REV));
    assert_eq!(members[1]["actual"], json!(wire::ABSENT_REV));
    assert_eq!(members[2]["actual"], json!(diverged_rev));
    assert!(
        !desks.peer.join(path_d).exists(),
        "nothing landed on refusal"
    );
}

#[test]
fn batch_refusal_sets_error_path_and_lands_nothing() {
    let desks = desks();
    let (body_a, parent_a, rev_a) = desks.minted();
    let mut conn = desks.conn(&desks.peer);

    // Member 1 fails bad_path -> error.path names it, member 0 does not land.
    let bad = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            {"path": ".git/config", "body": "# x\n", "rev": body_rev("# x\n"), "if_absent": true},
        ],
    }));
    assert_eq!(bad["error"]["code"], json!("bad_path"), "{bad}");
    assert_eq!(bad["error"]["path"], json!(".git/config"), "{bad}");
    assert_eq!(desks.peer_bytes(), CARD);

    // Member 1 fails file_not_found -> error.path names it, member 0 does not land.
    let missing = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            {"path": "agents/missing/m.md", "body": "# m\n", "rev": body_rev("# m\n"), "if_file_rev": parent_a},
        ],
    }));
    assert_eq!(
        missing["error"]["code"],
        json!("file_not_found"),
        "{missing}"
    );
    assert_eq!(
        missing["error"]["path"],
        json!("agents/missing/m.md"),
        "{missing}"
    );
    assert_eq!(desks.peer_bytes(), CARD);

    // Empty files, duplicate paths, mixed single+batch fields -> bad_request.
    for req in [
        json!({"op": "replicate", "files": []}),
        json!({
            "op": "replicate",
            "files": [
                {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
                {"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a},
            ],
        }),
        json!({
            "op": "replicate",
            "path": PATH,
            "files": [{"path": PATH, "body": body_a, "rev": rev_a, "if_file_rev": parent_a}],
        }),
    ] {
        let refused = conn.call(&req);
        assert_eq!(refused["error"]["code"], json!("bad_request"), "{refused}");
    }
    assert_eq!(desks.peer_bytes(), CARD);
}

#[test]
fn batch_exceeding_file_count_or_total_bytes_refuses_bad_request_naming_bound() {
    let desks = desks();
    let mut conn = desks.conn(&desks.peer);

    let small = "# x\n";
    let small_rev = body_rev(small);
    let too_many: Vec<Value> = (0..65)
        .map(|i| {
            json!({
                "path": format!("batch/f{i}.md"),
                "body": small,
                "rev": small_rev,
                "if_absent": true,
            })
        })
        .collect();
    let refused = conn.call(&json!({"op": "replicate", "files": too_many}));
    assert_eq!(refused["error"]["code"], json!("bad_request"), "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("64"),
        "refusal must name the 64-file bound: {refused}"
    );
    assert!(!desks.peer.join("batch/f0.md").exists());

    let big = format!("# Big\n\n{}\n", "a".repeat(8 * 1024 * 1024 + 1024));
    let big_rev = body_rev(&big);
    let refused_bytes = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": "batch/big0.md", "body": big, "rev": big_rev, "if_absent": true},
            {"path": "batch/big1.md", "body": big, "rev": big_rev, "if_absent": true},
        ],
    }));
    assert_eq!(
        refused_bytes["error"]["code"],
        json!("bad_request"),
        "{refused_bytes}"
    );
    let msg = refused_bytes["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("16 MiB") || msg.contains("16777216"),
        "refusal must name the 16 MiB bound: {refused_bytes}"
    );
    assert!(!desks.peer.join("batch/big0.md").exists());
}

#[test]
fn batch_all_unchanged_answers_ok_with_no_seq_and_no_delta() {
    let desks = desks();
    let card_rev = body_rev(CARD);
    let roster_rev = body_rev(TARGET);
    let mut conn = desks.conn(&desks.peer);
    let mut sub = desks.conn(&desks.peer);
    assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));

    let noop = conn.call(&json!({
        "op": "replicate",
        "files": [
            {"path": PATH, "body": CARD, "rev": card_rev, "if_file_rev": card_rev},
            {"path": "roster.md", "body": TARGET, "rev": roster_rev, "if_file_rev": roster_rev},
        ],
    }));
    assert_eq!(noop["ok"], json!(true), "{noop}");
    assert!(noop["body"].get("seq").is_none(), "{noop}");
    assert_eq!(
        noop["body"]["fingerprint_before"],
        noop["body"]["fingerprint_after"]
    );
    assert_eq!(noop["body"]["files"].as_array().unwrap().len(), 2);

    // Emit a real write to prove no prior Delta sat ahead of it on the sub stream.
    let own = conn.call(&json!({"op": "create", "path": "after-noop.md", "body": "# After\n"}));
    assert_eq!(own["ok"], json!(true), "{own}");
    let frame = sub.next_frame();
    assert_eq!(frame["delta"]["files"][0]["path"], json!("after-noop.md"));
}

#[test]
fn v2_session_neither_advertises_nor_accepts_replicate_batch() {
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
            .contains(&json!("replicate.batch")),
        "v2 hello must not advertise replicate.batch: {hi}"
    );
    let refused = v2.call(&json!({
        "op": "replicate",
        "files": [{"path": PATH, "body": body, "rev": rev, "if_file_rev": parent}],
    }));
    assert_eq!(refused["error"]["code"], json!("unknown_op"), "{refused}");
    assert_eq!(desks.peer_bytes(), CARD);
}
