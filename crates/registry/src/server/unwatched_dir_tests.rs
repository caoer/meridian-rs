//! A directory nobody watches, over a real daemon socket (merkle-spec §6.4,
//! the unwatched subtree): the kernel refuses its watch after the daemon
//! started, no event names what happens inside it, and every answer still
//! sees the disk.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{Config, ErrorCode, Rev, RunningServer, dispatch_read, during_preparation};
use crate::feed::{PlanePlan, WorkspaceFeed};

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
    fn call(&mut self, request: &Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
            let answer: Value = serde_json::from_str(&line).unwrap();
            if answer["error"]["code"] != "corpus_warming" {
                return answer;
            }
            assert!(Instant::now() < deadline, "still warming: {answer}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn read(&mut self, rel: &str) -> String {
        let answer = self.call(&json!({"op": "cat", "path": rel}));
        assert_eq!(answer["ok"], true, "cat {rel}: {answer}");
        answer.to_string()
    }

    fn world(&mut self) -> String {
        let answer = self.call(&json!({"op": "fingerprint"}));
        answer["body"]["fingerprint"].as_str().unwrap().to_owned()
    }

    fn docs(&mut self) -> Value {
        let answer = self.call(&json!({
            "id": 1, "op": "sql", "query": "SELECT path FROM doc ORDER BY path"
        }));
        assert_eq!(answer["body"]["state"], "FRESH_AT_SAMPLE", "{answer}");
        answer["body"]["rows"].clone()
    }

    fn append(&mut self, rel: &str, world: &str) -> Value {
        self.call(&json!({
            "op": "splice", "path": rel, "if_fingerprint": world,
            "edits": [{
                "target": {"hpath": [{"h": "T"}]},
                "edit": {"put": {"at": "end", "text": "MY LINE\n"}},
            }],
        }))
    }
}

/// A warm daemon on `ws` whose kernel has run out of watches, and the
/// directory `late` created after that: its watch is refused, and one read
/// has already absorbed whatever its creation told the feed.
struct Bench {
    server: RunningServer,
    conn: Conn,
    feed: Arc<WorkspaceFeed>,
    ws: PathBuf,
    _tmp: TempDir,
}

/// A daemon and a connection bound to a workspace of one document.
fn daemon(prepare: impl FnOnce(&RunningServer, &Path)) -> (TempDir, PathBuf, RunningServer, Conn) {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("a")).unwrap();
    std::fs::write(ws.join("a/one.md"), "# T\n\none\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    prepare(&server, &ws);
    let stream = UnixStream::connect(server.socket_path()).unwrap();
    let mut conn = Conn {
        writer: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
    };
    let hello = conn.call(&json!({
        "op": "hello", "proto": 1, "contract": "v3", "workspace": ws.to_str().unwrap(),
    }));
    assert_eq!(hello["ok"], true, "{hello}");
    conn.read("a/one.md");
    (tmp, ws, server, conn)
}

fn bench() -> Bench {
    bench_on(|_| ())
}

/// [`bench`] over what `prepare` puts in the workspace first, watched.
fn bench_on(prepare: impl FnOnce(&Path)) -> Bench {
    let (tmp, ws, server, mut conn) = daemon(|_, ws| prepare(ws));
    let feed = server.registry.live_feed(&ws).expect("a live feed");

    feed.set_fail_adds_max_watches(true);
    std::fs::create_dir(ws.join("late")).unwrap();
    std::fs::write(ws.join("late/x.md"), "# T\n\nversion one\n").unwrap();
    until("the watch to be refused", || {
        feed.incomplete_watch_count() == 1
    });
    assert!(conn.read("late/x.md").contains("version one"));
    conn.world();
    Bench {
        server,
        conn,
        feed,
        ws,
        _tmp: tmp,
    }
}

fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !holds() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write(ws: &Path, rel: &str, body: &str) {
    std::fs::write(ws.join(rel), body).unwrap();
}

#[test]
fn a_read_in_an_unwatched_directory_serves_the_disk() {
    let mut b = bench();
    for body in ["version two", "version three, longer"] {
        write(&b.ws, "late/x.md", &format!("# T\n\n{body}\n"));
        assert!(b.conn.read("late/x.md").contains(body), "{body}");
    }
    // A subdirectory of the unwatched one raises nothing either.
    std::fs::create_dir(b.ws.join("late/deep")).unwrap();
    write(&b.ws, "late/deep/y.md", "# T\n\ndeep one\n");
    assert!(b.conn.read("late/deep/y.md").contains("deep one"));
    write(&b.ws, "late/deep/y.md", "# T\n\ndeep two\n");
    assert!(b.conn.read("late/deep/y.md").contains("deep two"));
    b.server.shutdown();
}

#[test]
fn sql_lists_what_an_unwatched_directory_holds_now() {
    let mut b = bench();
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    write(&b.ws, "late/new.md", "# T\n");
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/new.md"], ["late/x.md"]])
    );
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/new.md"]]));
    b.server.shutdown();
}

/// A file a write door made after one look and a tool removed before the next
/// is in neither look; the memo alone knows it.
#[test]
fn a_file_no_look_ever_listed_leaves_with_the_disk() {
    let mut b = bench();
    let before = b.conn.world();
    let made = b.conn.call(&json!({
        "op": "create", "path": "late/y.md", "body": "# T\n\ny\n",
    }));
    assert_eq!(made["ok"], true, "{made}");
    std::fs::remove_file(b.ws.join("late/y.md")).unwrap();
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    assert_eq!(b.conn.world(), before, "the world is the disk's again");
    b.server.shutdown();
}

/// A domain config that ignores itself is no member, and its edit still moves
/// what the domain holds.
#[test]
fn an_unwatched_config_that_ignores_itself_is_still_obeyed() {
    let mut b = bench();
    let config =
        |ignored: &str| format!("---\nignore:\n  - \"meridian/**\"\n{ignored}---\n# Domain\n");
    std::fs::create_dir(b.ws.join("meridian")).unwrap();
    write(&b.ws, "meridian/domain.md", &config(""));
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    write(&b.ws, "meridian/domain.md", &config("  - \"a/**\"\n"));
    assert_eq!(b.conn.docs(), json!([["late/x.md"]]));
    let sweeps = b.feed.stats().rescans;
    assert_eq!(b.conn.docs(), json!([["late/x.md"]]));
    assert_eq!(
        b.feed.stats().rescans,
        sweeps,
        "obeyed once, not swept again"
    );
    b.server.shutdown();
}

/// The rules changed, and another caller's barrier finds the unwatched
/// directory quiet while sql walks under the new ones: that walk is the only
/// one each plane pays.
#[test]
fn a_change_of_rules_costs_each_plane_one_walk() {
    let config = |ignored: &str| format!("---\nignore:\n  - \"{ignored}/**\"\n---\n# Domain\n");
    let mut b = bench_on(|ws| {
        std::fs::create_dir(ws.join("meridian")).unwrap();
        write(ws, "meridian/domain.md", &config("archive"));
    });
    let all = json!([["a/one.md"], ["late/x.md"], ["meridian/domain.md"]]);
    // The second call finds both planes kept and quiet.
    assert_eq!(b.conn.docs(), all);
    assert_eq!(b.conn.docs(), all);
    let before = b.feed.stats();

    write(&b.ws, "meridian/domain.md", &config("a"));
    let (arrived, walking) = std::sync::mpsc::channel();
    let (go_on, release) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_base_walk.lock().unwrap() = Some((b.ws.clone(), arrived, release));
    let ruled = json!([["late/x.md"], ["meridian/domain.md"]]);
    std::thread::scope(|s| {
        let sql = s.spawn(|| b.conn.docs());
        walking
            .recv_timeout(Duration::from_secs(20))
            .expect("sql walks under the new rules");
        let seen = b.feed.cookie_barrier(&b.ws, Duration::from_secs(5));
        go_on.send(()).unwrap();
        assert_eq!(seen, crate::feed::CookieOutcome::Seen);
        assert_eq!(sql.join().unwrap(), ruled);
    });
    assert_eq!(b.conn.docs(), ruled);
    let after = b.feed.stats();
    assert_eq!(after.base_walks - before.base_walks, 1, "the .base plane");
    assert_eq!(
        after.exclusion_walks - before.exclusion_walks,
        1,
        "the exclusion plane"
    );
    b.server.shutdown();
}

/// Two looks list the same file, and between them a sweep read another one in
/// its place: the look answers to what the memo holds, not to the look before.
#[test]
fn a_directory_away_during_a_sweep_and_back_is_served() {
    let mut b = bench();
    std::fs::create_dir(b.ws.join("late/d")).unwrap();
    write(&b.ws, "late/d/y.md", "# T\n\ny\n");
    // Old enough that an equal stat proves equal bytes.
    std::thread::sleep(Duration::from_millis(2500));
    let before = b.conn.world();
    let away = b.ws.parent().unwrap().join("away");
    std::fs::rename(b.ws.join("late/d"), &away).unwrap();
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);
    assert_ne!(b.conn.world(), before, "the sweep sees it gone");
    std::fs::rename(&away, b.ws.join("late/d")).unwrap();
    assert_eq!(b.conn.world(), before);
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/d/y.md"], ["late/x.md"]])
    );
    b.server.shutdown();
}

/// The same for the two planes the feed keeps beside the memo: a walk that ran
/// between two looks holds a file neither listed.
#[test]
fn a_kept_plane_drops_a_file_no_look_ever_listed() {
    let b = bench();
    let root = fs::WorkspaceRoot(b.ws.clone());
    let domain = fs::domain::Domain::new();
    let look = || {
        let seen = b.feed.cookie_barrier(&b.ws, Duration::from_secs(5));
        assert_eq!(seen, crate::feed::CookieOutcome::Seen);
    };
    look();
    let keep = || {
        let bases = fs::base::base_snapshot_under(&root, &domain).unwrap();
        let index = fs::domain::build_fallback_index(&root, &domain);
        let (at, listings) = (b.feed.exclusion_epoch(), fs::IgnoredListings::default());
        b.feed
            .commit_base_full(b.feed.base_epoch(), domain.clone(), Arc::new(bases), 0);
        b.feed
            .commit_exclusion_full(at, domain.clone(), Arc::new(index), listings, 0);
    };
    // A quiet directory leaves both planes as they stand.
    write(&b.ws, "late/w.base", "views: []\n");
    write(&b.ws, "late/m.txt", "m\n");
    look();
    let older_walk = (
        b.feed.base_epoch(),
        fs::base::base_snapshot_under(&root, &domain).unwrap(),
    );
    keep();
    look();
    // A walk begun before that look no longer replaces what it confirmed.
    let kept = |b: &Bench| match b.feed.plan_base_walk(&domain) {
        PlanePlan::Reuse { value, .. } => value,
        _ => panic!("the quiet plane is reused"),
    };
    let confirmed = kept(&b);
    let (began, snapshot) = older_walk;
    b.feed
        .commit_base_full(began, domain.clone(), Arc::new(snapshot), 0);
    assert!(Arc::ptr_eq(&kept(&b), &confirmed));
    assert!(
        matches!(b.feed.plan_base_walk(&domain), PlanePlan::Reuse { .. })
            && matches!(
                b.feed.plan_exclusion_index(&domain),
                PlanePlan::Reuse { .. }
            ),
        "nothing changed, nothing is patched"
    );

    write(&b.ws, "late/v.base", "views: []\n");
    write(&b.ws, "late/n.txt", "n\n");
    let bases = fs::base::base_snapshot_under(&root, &domain).unwrap();
    let excluded = fs::domain::build_fallback_index(&root, &domain);
    assert!(bases.members.iter().any(|m| m.path == "late/v.base"));
    assert!(excluded.contains_path(Path::new("late/n.txt")));
    b.feed
        .commit_base_full(b.feed.base_epoch(), domain.clone(), Arc::new(bases), 0);
    b.feed.commit_exclusion_full(
        b.feed.exclusion_epoch(),
        domain.clone(),
        Arc::new(excluded),
        fs::IgnoredListings::default(),
        0,
    );
    std::fs::remove_file(b.ws.join("late/v.base")).unwrap();
    std::fs::remove_file(b.ws.join("late/n.txt")).unwrap();
    look();
    let verifies =
        |removed: &std::collections::BTreeSet<PathBuf>| removed.contains(Path::new("late"));
    assert!(
        matches!(b.feed.plan_base_walk(&domain), PlanePlan::Patch { removed_prefixes, .. }
            if verifies(&removed_prefixes)),
        "the .base plane"
    );
    assert!(
        matches!(b.feed.plan_exclusion_index(&domain), PlanePlan::Patch { removed_prefixes, .. }
            if verifies(&removed_prefixes)),
        "the exclusion plane"
    );
    b.server.shutdown();
}

/// The lost write: a world token taken before an edit nobody saw, spent on
/// the edited file after a read in between.
#[test]
fn a_world_token_older_than_an_unseen_edit_is_refused() {
    let mut b = bench();
    let before = b.conn.world();
    write(&b.ws, "late/x.md", "# T\n\nversion one\nOTHER WRITER\n");
    assert!(b.conn.read("late/x.md").contains("OTHER WRITER"));
    assert_ne!(b.conn.world(), before, "the edit moves the world");
    let refused = b.conn.append("late/x.md", &before);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"]["code"], "fingerprint_mismatch",
        "{refused}"
    );
    let disk = std::fs::read_to_string(b.ws.join("late/x.md")).unwrap();
    assert!(!disk.contains("MY LINE"), "nothing landed: {disk}");
    b.server.shutdown();
}

/// The same edit made while the door prepares: the look at the directory is
/// taken, no event follows it, and the guard it was taken for is stale.
#[test]
fn a_tree_guard_sees_an_unwatched_edit_made_during_preparation() {
    for scope in [None, Some("late")] {
        let mut b = bench();
        write(&b.ws, "late/target.md", "# T\n\ntarget\n");
        write(&b.ws, "late/sibling.md", "# T\n\nv1\n");
        let world = b.conn.world();
        let mut request = json!({
            "op": "splice", "path": "late/target.md",
            "edits": [{
                "target": {"hpath": [{"h": "T"}]},
                "edit": {"put": {"at": "content", "text": "\nMY LINE\n"}},
            }],
        });
        if let Some(folder) = scope {
            let cache = b.server.registry().domain_cache(&b.ws);
            let token = cache.lock().unwrap().scope_token(Path::new(folder));
            let Ok(fs::ScopeToken::Token(token)) = token else {
                panic!("expected a folder token");
            };
            request["guards"] = json!([{"scope": folder, "fingerprint": token.0}]);
        } else {
            request["if_root"] = json!(world);
        }
        let op = wire_serve::decode::decode(request.as_object().unwrap(), Rev::V3).unwrap();
        let ws = b.ws.clone();
        during_preparation(move || {
            write(
                &ws,
                "late/sibling.md",
                "# T\n\nchanged during preparation\n",
            );
        });
        let refusal = dispatch_read(
            b.server.registry(),
            Some(&b.ws),
            &mut None,
            Some(1),
            op,
            true,
            None,
        )
        .expect_err("the guard is stale");
        assert!(
            matches!(
                refusal.code,
                ErrorCode::RootMismatch | ErrorCode::WorkspaceBusy
            ),
            "{refusal:?}"
        );
        let target = std::fs::read_to_string(b.ws.join("late/target.md")).unwrap();
        assert_eq!(target, "# T\n\ntarget\n");
        b.server.shutdown();
    }
}

/// The limit met before the daemon started: no watcher at all. Every answer
/// takes the floor, which reads the disk.
#[test]
fn a_daemon_whose_watcher_never_started_serves_the_disk() {
    let (_tmp, ws, server, mut conn) = daemon(|server, ws| {
        server.fail_next_watcher_start(ws, "OS file watch limit reached.");
    });
    assert!(server.registry.live_feed(&ws).is_none(), "no feed");
    let observe = || {
        let cache = server.registry.domain_cache(&ws);
        server
            .registry
            .door_observation(&ws, &cache, Duration::from_secs(5))
            .unwrap()
    };
    let (world, door) = (conn.world(), observe());
    write(&ws, "a/one.md", "# T\n\ntwo\nOTHER WRITER\n");
    assert_ne!(observe(), door);
    assert!(conn.read("a/one.md").contains("OTHER WRITER"));
    assert_ne!(conn.world(), world);
    let refused = conn.append("a/one.md", &world);
    assert_eq!(
        refused["error"]["code"], "fingerprint_mismatch",
        "{refused}"
    );
    write(&ws, "a/new.md", "# T\n");
    assert_eq!(conn.docs(), json!([["a/new.md"], ["a/one.md"]]));
    write(&ws, "a/one.md", "# T\n\nthree\n");
    assert!(conn.read("a/one.md").contains("three"));
    server.shutdown();
}

/// The observation a wide guard is decided on sees the edit with no read in
/// between.
#[test]
fn the_door_observation_sees_an_unwatched_edit() {
    let b = bench();
    let cache = b.server.registry.domain_cache(&b.ws);
    let observe = || {
        b.server
            .registry
            .door_observation(&b.ws, &cache, Duration::from_secs(5))
            .unwrap()
    };
    let before = observe();
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    assert_ne!(observe(), before);
    b.server.shutdown();
}

/// One refused watch costs the unwatched directory, never the workspace: no
/// answer after it takes the full sweep.
#[test]
fn an_unwatched_directory_does_not_send_answers_to_the_floor() {
    let mut b = bench();
    let rescans = b.feed.stats().rescans;
    for n in 0..5 {
        write(&b.ws, "late/x.md", &format!("# T\n\nedit {n}\n"));
        assert!(b.conn.read("late/x.md").contains(&format!("edit {n}")));
        std::fs::create_dir(b.ws.join(format!("late-{n}"))).unwrap();
        write(&b.ws, &format!("late-{n}/z.md"), "# T\n\nz\n");
        b.conn.read(&format!("late-{n}/z.md"));
        assert!(
            b.server
                .registry
                .currency_refresh(&b.ws, Duration::from_secs(5))
                .unwrap()
                .1,
            "vouched, not floored"
        );
    }
    assert_eq!(b.feed.stats().rescans, rescans, "no sweep was marked");
    b.server.shutdown();
}

/// Run `lost` while the kernel queue is full, so nothing it does is told, and
/// return once the feed has met the overflow.
fn in_a_queue_overflow(b: &Bench, lost: impl FnOnce(&Path)) {
    let slots: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    while_the_watcher_waits(b, |ws| {
        // Two files in turn, so the kernel merges no two events.
        let mut files =
            ["a/f.txt", "a/g.txt"].map(|rel| std::fs::File::create(ws.join(rel)).unwrap());
        for n in 0..=slots {
            files[n % 2].write_all(b"x").unwrap();
        }
        lost(ws);
    });
    until("the overflow", || {
        let marked = b.feed.rescan_record();
        marked.contains(&crate::feed::RescanCause::Overflow)
    });
}

/// Hold the watcher on one sighting while `unread` runs, so its events wait
/// in the kernel's queue together.
fn while_the_watcher_waits(b: &Bench, unread: impl FnOnce(&Path)) {
    let (sighted, resume) = b.feed.park_after_sightings();
    let feed = Arc::clone(&b.feed);
    let ws = b.ws.clone();
    let parked = std::thread::spawn(move || feed.cookie_barrier(&ws, Duration::from_secs(60)));
    sighted.recv().unwrap();
    unread(&b.ws);
    drop(resume);
    drop(sighted);
    parked.join().unwrap();
}

/// A directory moved out of the tree in an overflow, with a new one at its
/// path: the old one's watch must not speak for the new one.
#[test]
fn a_replaced_directory_hears_nothing_from_the_old_one() {
    let mut b = bench();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    std::fs::create_dir_all(b.ws.join("z/sub")).unwrap();
    std::fs::create_dir(b.ws.join(".trash")).unwrap();
    let watched = |b: &mut Bench| {
        until("every directory to be watched", || {
            b.conn.world();
            b.feed.incomplete_watch_count() == 0
        });
    };
    watched(&mut b);
    in_a_queue_overflow(&b, |ws| {
        std::fs::rename(ws.join("z"), ws.join(".trash/z")).unwrap();
        std::fs::create_dir_all(ws.join("z/sub")).unwrap();
        write(ws, "z/sub/x.md", "# T\n\nversion one\n");
    });
    // Until the feed vouches, the walk after the overflow may be to come.
    until("the feed to vouch again", || {
        let pass = b
            .server
            .registry
            .currency_refresh(&b.ws, Duration::from_secs(5));
        pass.unwrap().1
    });
    std::fs::remove_dir_all(b.ws.join(".trash/z")).unwrap();
    b.conn.world();
    for body in ["version two", "version three"] {
        let before = b.conn.world();
        write(&b.ws, "z/sub/x.md", &format!("# T\n\n{body}\n"));
        assert_ne!(b.conn.world(), before, "{body} moves the world");
    }
    b.server.shutdown();
}

/// A directory replaced by a link to a watched one before its create is read:
/// the link must not take that directory's watch.
#[test]
fn a_link_in_place_of_a_new_directory_takes_no_watch() {
    real_sub_is_heard_after(|ws| {
        std::fs::create_dir(ws.join("d")).unwrap();
        std::fs::remove_dir(ws.join("d")).unwrap();
        std::os::unix::fs::symlink("real", ws.join("d")).unwrap();
    });
}

/// The same with the link above the new directory.
#[test]
fn a_link_above_a_new_directory_takes_no_watch() {
    real_sub_is_heard_after(|ws| {
        std::fs::create_dir(ws.join("z/sub")).unwrap();
        std::fs::rename(ws.join("z"), ws.join(".trash/z")).unwrap();
        std::os::unix::fs::symlink("real", ws.join("z")).unwrap();
    });
}

fn real_sub_is_heard_after(unread: impl FnOnce(&Path)) {
    let mut b = bench();
    std::fs::create_dir(b.ws.join(".trash")).unwrap();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    std::fs::create_dir_all(b.ws.join("real/sub")).unwrap();
    std::fs::create_dir(b.ws.join("z")).unwrap();
    write(&b.ws, "real/sub/x.md", "# T\n\nversion one\n");
    until("every directory to be watched", || {
        b.conn.world();
        b.feed.incomplete_watch_count() == 0
    });
    while_the_watcher_waits(&b, unread);
    b.conn.world();
    for body in ["version two", "version three"] {
        let before = b.conn.world();
        write(&b.ws, "real/sub/x.md", &format!("# T\n\n{body}\n"));
        assert_ne!(b.conn.world(), before, "{body} moves the world");
    }
    b.server.shutdown();
}

/// The queue overflows and loses `lost`, and the walk that follows meets the
/// watch limit before it reaches `z`. Every edit in `dirs` moves the world.
fn edits_are_seen_after(lost: impl FnOnce(&Path), dirs: &[&str]) {
    let mut b = bench();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    std::fs::create_dir(b.ws.join("z")).unwrap();
    write(&b.ws, "z/x.md", "# T\n\nold z\n");
    until("every directory to be watched", || {
        b.conn.world();
        b.feed.incomplete_watch_count() == 0
    });

    b.feed.set_fail_adds_max_watches(true);
    in_a_queue_overflow(&b, |ws| {
        lost(ws);
        // The walk lists the root in no known order: many places to meet the
        // limit ahead of `z`.
        for n in 0..64 {
            std::fs::create_dir(ws.join(format!("new-{n}"))).unwrap();
        }
    });
    until("the feed to vouch again", || {
        let pass = b
            .server
            .registry
            .currency_refresh(&b.ws, Duration::from_secs(5));
        pass.unwrap().1
    });
    for body in ["version two", "version three"] {
        for dir in dirs {
            let before = b.conn.world();
            write(&b.ws, &format!("{dir}/x.md"), &format!("# T\n\n{body}\n"));
            assert_ne!(b.conn.world(), before, "{body} in {dir} moves the world");
        }
    }
    b.server.shutdown();
}

/// The watch still on the books for `z` is the removed directory's.
#[test]
fn a_directory_replaced_in_an_overflow_at_the_limit_serves_the_disk() {
    edits_are_seen_after(
        |ws| {
            std::fs::remove_dir_all(ws.join("z")).unwrap();
            std::fs::create_dir(ws.join("z")).unwrap();
            write(ws, "z/x.md", "# T\n\nversion one\n");
        },
        &["z"],
    );
}

/// The watch on the books for `z` lives on, and is `a`'s now: dropping it with
/// `z` would blind `a`.
#[test]
fn a_directory_renamed_away_in_an_overflow_keeps_its_watch() {
    edits_are_seen_after(
        |ws| {
            std::fs::rename(ws.join("z"), ws.join("a-was-z")).unwrap();
            std::fs::create_dir(ws.join("z")).unwrap();
            write(ws, "z/x.md", "# T\n\nversion one\n");
        },
        &["a-was-z", "z"],
    );
}

/// A create lost to a full kernel queue: the directory was never armed and no
/// error says so.
#[test]
fn a_directory_whose_create_overflowed_the_queue_serves_the_disk() {
    let mut b = bench();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    in_a_queue_overflow(&b, |ws| {
        std::fs::create_dir(ws.join("lost")).unwrap();
        write(ws, "lost/x.md", "# T\n\nversion one\n");
    });
    for body in ["version two", "version three"] {
        let before = b.conn.world();
        write(&b.ws, "lost/x.md", &format!("# T\n\n{body}\n"));
        assert_ne!(b.conn.world(), before, "{body} moves the world");
        assert!(b.conn.read("lost/x.md").contains(body), "{body}");
    }
    until("the tree to be armed again", || {
        b.conn.world();
        b.feed.incomplete_watch_count() == 0
    });
    write(&b.ws, "lost/x.md", "# T\n\nversion four\n");
    assert!(b.conn.read("lost/x.md").contains("version four"));
    b.server.shutdown();
}

fn every_directory_watched(b: &mut Bench) {
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    until("every directory to be watched", || {
        b.conn.world();
        b.feed.incomplete_watch_count() == 0
    });
}

fn exchange(ws: &Path, a: &str, b: &str) {
    let [a, b] = [a, b].map(|rel| {
        std::ffi::CString::new(ws.join(rel).into_os_string().into_encoded_bytes()).unwrap()
    });
    // SAFETY: both are NUL-terminated path strings that outlive the call.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
}

/// An exchange names `b` as arrived and then as departed. Where one read of the
/// queue ends between the two, the departure is read after `b` was armed.
#[test]
fn exchanged_directories_keep_their_watches() {
    const PAIRS: usize = 40;
    let mut b = bench();
    for n in 0..PAIRS {
        for dir in ["a", "b"] {
            std::fs::create_dir(b.ws.join(format!("{dir}{n}"))).unwrap();
            write(&b.ws, &format!("{dir}{n}/x.md"), &format!("# T\n\n{dir}\n"));
        }
    }
    every_directory_watched(&mut b);
    while_the_watcher_waits(&b, |ws| {
        for n in 0..PAIRS {
            exchange(ws, &format!("a{n}"), &format!("b{n}"));
            // 5 events of 32 bytes a round against 32 in a read: the reads end
            // at every place in a round.
            std::fs::create_dir(ws.join(format!(".f{n}"))).unwrap();
        }
    });
    b.conn.world();
    let mut unseen = Vec::new();
    for n in 0..PAIRS {
        for dir in ["a", "b"] {
            let rel = format!("{dir}{n}/x.md");
            let before = b.conn.world();
            write(&b.ws, &rel, "# T\n\nedited after the exchange\n");
            if b.conn.world() == before {
                unseen.push(rel);
            }
        }
    }
    assert_eq!(unseen, Vec::<String>::new(), "edits no answer saw");
    b.server.shutdown();
}

/// Behind an overflow wait a change of the root's metadata, which arms the
/// whole tree at once, and an older removal of `p`. The `p` made after it, its
/// create lost, is armed by then and must stay so.
#[test]
fn a_removal_older_than_the_walk_after_an_overflow_drops_no_watch() {
    let mut b = bench();
    std::fs::create_dir(b.ws.join("p")).unwrap();
    every_directory_watched(&mut b);
    let slots: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Two files in turn, so the kernel merges no two events.
    let mut files =
        ["a/f.txt", "a/g.txt"].map(|rel| std::fs::File::create(b.ws.join(rel)).unwrap());
    let mut events = |count: usize| {
        for n in 0..count {
            files[n % 2].write_all(b"x").unwrap();
        }
    };
    let barrier = || {
        let (feed, ws) = (Arc::clone(&b.feed), b.ws.clone());
        std::thread::spawn(move || feed.cookie_barrier(&ws, Duration::from_secs(60)))
    };

    let (sighted, resume) = b.feed.park_after_sightings();
    let first = barrier();
    let serial = sighted.recv().unwrap();
    // Read before the second stop, which leaves these slots free there.
    events(200);
    let second = barrier();
    until("the second sentinel", || b.feed.cookie_written() > serial);
    events(slots + 1);
    // One sentinel is sighted several times. Stop at the second one: only there
    // has a part of the queue been read.
    loop {
        resume.send(()).unwrap();
        if sighted.recv().unwrap() != serial {
            break;
        }
    }
    let mode = std::fs::metadata(&b.ws).unwrap().permissions();
    std::fs::set_permissions(&b.ws, mode).unwrap();
    events(40); // the removal comes in a later read than the change above
    std::fs::remove_dir(b.ws.join("p")).unwrap();
    events(400);
    std::fs::create_dir(b.ws.join("p")).unwrap();
    write(&b.ws, "p/x.md", "# T\n\nversion one\n");
    drop(resume);
    drop(sighted);
    first.join().unwrap();
    second.join().unwrap();

    until("the feed to vouch again", || {
        let pass = b
            .server
            .registry
            .currency_refresh(&b.ws, Duration::from_secs(5));
        pass.unwrap().1
    });
    for body in ["version two", "version three"] {
        let before = b.conn.world();
        write(&b.ws, "p/x.md", &format!("# T\n\n{body}\n"));
        assert_ne!(b.conn.world(), before, "{body} moves the world");
    }
    b.server.shutdown();
}

/// The watch comes back on its own once the kernel admits one, and what
/// changed up to that moment is not lost.
#[test]
fn the_watch_is_armed_again_when_the_kernel_has_room() {
    let mut b = bench();
    b.feed.set_rearm_every(Duration::ZERO);
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    b.feed.set_fail_adds_max_watches(false);
    until("the watch to be armed", || {
        b.conn.world();
        b.feed.incomplete_watch_count() == 0
    });
    assert!(b.conn.read("late/x.md").contains("version two"));
    write(&b.ws, "late/x.md", "# T\n\nversion three\n");
    assert!(b.conn.read("late/x.md").contains("version three"));
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    assert_eq!(b.conn.docs(), json!([["a/one.md"]]));
    b.server.shutdown();
}

/// A slow look at unwatched directories obeys the barrier's deadline — both
/// inside its own walk and when waiting behind an in-flight look — returning
/// `Unproven` without opening a doubt or holding the write lock past budget.
#[test]
fn a_slow_unwatched_look_respects_its_deadline() {
    let mut b = bench();
    for i in 0..79 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    let cache = b.server.registry.domain_cache(&b.ws);
    let rescans_before = b.feed.stats().rescans;

    // 80 dirs * 35ms = 2.8s full look at least; a 120ms probe must return
    // None mid-walk, well before the look finishes, without collapsing doubt.
    // The margin is the host's: a busy CI box wakes a waiter hundreds of ms
    // late.
    b.feed.set_look_dir_delay(Some(Duration::from_millis(35)));
    let started = Instant::now();
    let probe =
        b.server
            .registry
            .door_observation_vouched(&b.ws, &cache, Duration::from_millis(120));
    let elapsed = started.elapsed();
    assert!(
        probe.is_none(),
        "probe past deadline must return None, not vouch after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1_500),
        "probe exceeded deadline: {elapsed:?}"
    );
    assert_eq!(
        b.feed.stats().rescans,
        rescans_before,
        "look timeout must not collapse doubt"
    );

    // Concurrent barrier with a short budget waiting behind a long in-flight
    // look must time out at its own deadline without breaking the in-flight one.
    let feed = Arc::clone(&b.feed);
    let ws = b.ws.clone();
    let long = std::thread::spawn(move || feed.cookie_barrier(&ws, Duration::from_secs(60)));
    std::thread::sleep(Duration::from_millis(60));
    let wait_started = Instant::now();
    let short =
        b.server
            .registry
            .door_observation_vouched(&b.ws, &cache, Duration::from_millis(80));
    let wait_elapsed = wait_started.elapsed();
    let still_looking = !long.is_finished();
    assert!(short.is_none(), "waiter past deadline must return None");
    assert!(
        still_looking && wait_elapsed < Duration::from_millis(1_500),
        "waiter parked on in-flight look: {wait_elapsed:?}"
    );
    assert_eq!(
        long.join().unwrap(),
        crate::feed::CookieOutcome::Seen,
        "in-flight look with enough budget still completes"
    );

    // Recovery once the look is fast again.
    b.feed.set_look_dir_delay(None);
    write(&b.ws, "late/d11/x.md", "# T\n\nafter\n");
    assert!(b.conn.read("late/d11/x.md").contains("after"));
    b.server.shutdown();
}

/// A subscriber receives a delta frame for an external edit in an unwatched
/// directory without waiting for the 30 s backstop (`DETECT_FLOOR_CADENCE`).
#[test]
fn a_subscriber_hears_an_unwatched_edit_without_waiting_for_the_backstop() {
    let b = bench();
    let stream = UnixStream::connect(b.server.socket_path()).unwrap();
    let mut sub = Conn {
        writer: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
    };
    let hello = sub.call(&json!({
        "op": "hello", "proto": 1, "contract": "v3", "workspace": b.ws.to_str().unwrap(),
    }));
    assert_eq!(hello["ok"], true, "{hello}");
    let ack = sub.call(&json!({"op": "sub"}));
    assert_eq!(ack["ok"], true, "sub ack: {ack}");
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // Let one detect tick settle on the quiet baseline.
    std::thread::sleep(Duration::from_millis(350));
    let edited_at = Instant::now();
    write(&b.ws, "late/x.md", "# T\n\nsubscriber edit\n");

    let mut line = String::new();
    let n = sub.reader.read_line(&mut line).unwrap_or(0);
    let delay = edited_at.elapsed();
    assert!(
        n > 0,
        "subscriber heard nothing in {delay:?} after edit in unwatched dir"
    );
    assert!(
        line.contains("late/x.md"),
        "pushed frame after {delay:?} did not name late/x.md: {line}"
    );
    assert!(
        delay < Duration::from_secs(5),
        "subscriber waited too long: {delay:?}"
    );
    b.server.shutdown();
}

/// When an unwatched-directory look takes longer than `DETECT_CADENCE` (250 ms),
/// edits in watched directories still reach subscribers promptly (without
/// waiting for the 30 s backstop) while the flock-held probe keeps its 250 ms
/// bound.
#[test]
fn a_subscriber_hears_a_watched_edit_when_unwatched_look_exceeds_detect_cadence() {
    let b = bench();
    for i in 0..12 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    let stream = UnixStream::connect(b.server.socket_path()).unwrap();
    let mut sub = Conn {
        writer: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
    };
    let hello = sub.call(&json!({
        "op": "hello", "proto": 1, "contract": "v3", "workspace": b.ws.to_str().unwrap(),
    }));
    assert_eq!(hello["ok"], true, "{hello}");
    let ack = sub.call(&json!({"op": "sub"}));
    assert_eq!(ack["ok"], true, "sub ack: {ack}");
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // 13 dirs * 50ms = ~650ms (> 250ms DETECT_CADENCE, < 2s unlocked budget).
    b.feed.set_look_dir_delay(Some(Duration::from_millis(50)));
    std::thread::sleep(Duration::from_millis(350));
    let edited_at = Instant::now();
    write(&b.ws, "a/one.md", "# T\n\nwatched edit under slow look\n");

    let mut line = String::new();
    let n = sub.reader.read_line(&mut line).unwrap_or(0);
    let delay = edited_at.elapsed();
    assert!(
        n > 0,
        "subscriber heard nothing in {delay:?} for watched edit under 650ms unwatched look"
    );
    assert!(
        line.contains("a/one.md"),
        "pushed frame after {delay:?} did not name a/one.md: {line}"
    );
    assert!(
        delay < Duration::from_secs(5),
        "subscriber waited too long for watched edit: {delay:?}"
    );
    b.feed.set_look_dir_delay(None);
    b.server.shutdown();
}

/// A file created in an unwatched directory, read by an unlocked floor sweep,
/// and deleted before the sweep commits must not be vouched back after a
/// barrier's look has already seen it gone.
#[test]
fn a_deleted_unwatched_file_does_not_return_through_a_running_sweep() {
    let mut b = bench();
    write(&b.ws, "late/ghost.md", "# T\n\nghost\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (arrived_tx, arrived) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), arrived_tx, release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    arrived.recv_timeout(Duration::from_secs(5)).unwrap();

    std::fs::remove_file(b.ws.join("late/ghost.md")).unwrap();
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    drop(b.server.registry.domain_cache(&b.ws));

    release.send(()).unwrap();
    let (root, _) = sweep.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        root, disk,
        "the sweep commit must not restore an unwatched file a look already saw deleted"
    );
    assert_eq!(
        b.server
            .registry
            .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
            .0,
        disk
    );
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    b.server.shutdown();
}

/// A pipe at `meridian/domain.md` must not hang daemon readers (`fingerprint`).
#[test]
fn a_pipe_as_the_domain_config_holds_no_reader() {
    let (_tmp, ws, server, mut conn) = daemon(|_, _| ());
    std::fs::create_dir_all(ws.join("meridian")).unwrap();
    let pipe = ws.join("meridian/domain.md");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let (done, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(conn.call(&json!({"op": "fingerprint"})));
    });
    let res = answered.recv_timeout(Duration::from_secs(5));
    if res.is_err() {
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe);
    }
    let answer = res.expect("the config pipe holds its reader");
    assert_eq!(answer["ok"], false, "{answer}");
    server.shutdown();
}

/// Removing a pipe must answer promptly and leave `.meridian/write.lock` free.
#[test]
fn removing_a_pipe_leaves_the_write_lock_free() {
    let (_tmp, ws, server, mut conn) = daemon(|_, _| ());
    let pipe = ws.join("pipe.md");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let (done, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(conn.call(&json!({
            "op": "remove", "path": "pipe.md", "if_file_rev": "x",
        })));
    });
    let res = answered.recv_timeout(Duration::from_secs(5));
    let lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone()));
    if res.is_err() {
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe);
    }
    let answer = res.expect("the pipe holds remove under the write flock");
    assert_eq!(answer["ok"], false, "{answer}");
    drop(lock.expect("the write flock is free"));
    server.shutdown();
}

/// Creating over an existing pipe must answer promptly and leave `.meridian/write.lock` free.
#[test]
fn a_create_on_a_pipe_answers_and_frees_the_write_lock() {
    let (_tmp, ws, server, mut conn) = daemon(|_, _| ());
    let pipe = ws.join("pipe.md");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(conn.call(&json!({
            "op": "create", "path": "pipe.md", "body": "# P\n",
        })));
    });
    let first = rx.recv_timeout(Duration::from_secs(5));
    let lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone()));
    if first.is_err() {
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe);
    }
    let answer = first.expect("create on a pipe never answered");
    assert_eq!(answer["ok"], false, "{answer}");
    drop(lock.expect("the write lock is still held"));
    server.shutdown();
}

/// A wire `remove` with a slow unwatched-directory look (> 2 s) must complete
/// within the single admission deadline instead of spending three 250 ms
/// `DETECT_CADENCE` probe rounds and either refusing or outlasting the 10 s
/// client deadline.
#[test]
fn remove_with_slow_unwatched_look_finishes_within_client_deadline() {
    let mut b = bench();
    for i in 0..12 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    write(&b.ws, "a/two.md", "# T\n\ntwo\n");
    let read_ans = b.conn.call(&json!({"op": "read", "path": "a/two.md"}));
    assert_eq!(read_ans["ok"], true, "{read_ans}");
    let toc_rev = read_ans["body"]["file_rev"].as_str().unwrap().to_owned();

    b.feed.set_look_dir_delay(Some(Duration::from_millis(170)));
    let asked = Instant::now();
    let answer = b.conn.call(&json!({
        "op": "remove",
        "path": "a/two.md",
        "if_file_rev": toc_rev,
    }));
    let elapsed = asked.elapsed();
    b.feed.set_look_dir_delay(None);
    eprintln!("REMOVE_SLOW_LOOK elapsed={elapsed:?} answer={answer}");
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(
        elapsed < Duration::from_secs(10),
        "remove outlasted 10 s client deadline: {elapsed:?}"
    );
    b.server.shutdown();
}

/// PR #576 R4 P1 #1 (`remove_op.rs:302`): when an unwatched-directory
/// referrer lands between `warm_generation_until` and `.meridian/write.lock`
/// while a slow unwatched look causes `VouchedProbe::LookTimedOut`, a vouching
/// attempt must NOT fall through to `plane.chain_head()` and unlink the
/// referenced target; it must `DriftRetry`, re-warm off-lock, and refuse.
#[test]
fn remove_with_unwatched_referrer_during_slow_look_refuses_remove() {
    let mut b = bench();
    for i in 0..6 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    write(&b.ws, "a/two.md", "# T\n\ntwo\n");
    let read_ans = b.conn.call(&json!({"op": "read", "path": "a/two.md"}));
    assert_eq!(read_ans["ok"], true, "{read_ans}");
    let toc_rev = read_ans["body"]["file_rev"].as_str().unwrap().to_owned();

    b.feed.set_look_dir_delay(Some(Duration::from_millis(80)));
    let args = wire_serve::write::RemoveArgs {
        id: None,
        path: wire::Path("a/two.md".to_owned()),
        actor: None,
        now: None,
        if_root: None,
        if_file_rev: Some(wire::NodeRev(toc_rev)),
        dry: false,
    };
    let ws_clone = b.ws.clone();
    let res = crate::remove_op::serve_inner_until(
        &b.server.registry,
        &b.ws,
        &args,
        Some(Instant::now() + Duration::from_secs(8)),
        |attempt, _| {
            if attempt == 0 {
                write(&ws_clone, "late/d0/cite.md", "# Cite\n\nSee [[two]].\n");
            }
        },
    );
    b.feed.set_look_dir_delay(None);
    let err = res.expect_err("unwatched-dir referrer added before write.lock must refuse remove");
    assert_eq!(err.code, ErrorCode::RemoveRefused, "{err:?}");
    assert!(
        b.ws.join("a/two.md").exists(),
        "referenced target must stay on disk"
    );
    b.server.shutdown();
}

/// PR #576 R4 P1 #2 (`remove_op.rs:181`): with `if_root: None` and a watched-
/// directory referrer plus memo contention during a slow unwatched look
/// (`LookTimedOut`), skipping `plane.follow_feed()` and swallowing
/// `apply_pending_and_lock` failure must NOT let `plane.chain_head()` return
/// a stale root and unlink the referenced target.
#[test]
fn remove_without_if_root_sees_watched_referrer_on_look_timeout_and_contention() {
    let mut b = bench();
    for i in 0..6 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    write(&b.ws, "a/two.md", "# T\n\ntwo\n");
    let read_ans = b.conn.call(&json!({"op": "read", "path": "a/two.md"}));
    assert_eq!(read_ans["ok"], true, "{read_ans}");
    let toc_rev = read_ans["body"]["file_rev"].as_str().unwrap().to_owned();

    b.feed.set_look_dir_delay(Some(Duration::from_millis(80)));
    let args = wire_serve::write::RemoveArgs {
        id: None,
        path: wire::Path("a/two.md".to_owned()),
        actor: None,
        now: None,
        if_root: None,
        if_file_rev: Some(wire::NodeRev(toc_rev)),
        dry: false,
    };
    let ws_clone = b.ws.clone();
    let feed_clone = Arc::clone(&b.feed);
    let mut holder: Option<std::thread::JoinHandle<()>> = None;
    let res = crate::remove_op::serve_inner_until(
        &b.server.registry,
        &b.ws,
        &args,
        Some(Instant::now() + Duration::from_secs(8)),
        |attempt, _| {
            if attempt == 0 {
                write(&ws_clone, "a/cite.md", "# Cite\n\nSee [[two]].\n");
                let feed = Arc::clone(&feed_clone);
                let (locked_tx, locked_rx) = std::sync::mpsc::channel();
                holder = Some(std::thread::spawn(move || {
                    // Hold `feed.lock_apply` across `door_observation_probe`'s
                    // 250 ms `LookTimedOut` return so `apply_pending_and_lock(Duration::ZERO)`
                    // returns `WouldBlock`.
                    let _apply = feed.lock_apply(None).unwrap();
                    let _ = locked_tx.send(());
                    std::thread::sleep(Duration::from_millis(450));
                }));
                locked_rx.recv().unwrap();
            }
        },
    );
    if let Some(h) = holder {
        let _ = h.join();
    }
    b.feed.set_look_dir_delay(None);
    let err = res.expect_err("watched-dir referrer added before write.lock must refuse remove");
    assert_eq!(err.code, ErrorCode::RemoveRefused, "{err:?}");
    assert!(
        b.ws.join("a/two.md").exists(),
        "referenced target must stay on disk"
    );
    b.server.shutdown();
}

/// An unwatched look that began before a running unlocked floor sweep was
/// prepared must not suppress that sweep's prefix on commit: edits and newly
/// created files under `late/` observed by the newer sweep must land in the
/// sweep's committed root.
#[test]
fn an_older_unwatched_look_does_not_suppress_a_newer_sweep() {
    let mut b = bench();
    let stale_root = b.conn.world();

    // Start a look on `late/` (sees only `late/x.md` v1) and park it after the
    // directory listing finishes, before `finish_look`.
    let (look_arrived_tx, look_arrived) = std::sync::mpsc::channel();
    let (look_release, look_release_rx) = std::sync::mpsc::channel();
    b.feed
        .set_pause_after_listing(look_arrived_tx, look_release_rx);
    let feed = Arc::clone(&b.feed);
    let ws = b.ws.clone();
    let look =
        std::thread::spawn(move || feed.cookie_barrier(&ws, crate::registry::DOOR_COOKIE_TIMEOUT));
    look_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("look parked after listing late/");

    // Edit `late/x.md` and create `late/new.md` after the look listed `late/`,
    // open a doubt, and start a floor sweep (prepared strictly after the look
    // started). The sweep reads both writes and parks before commit.
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    write(&b.ws, "late/new.md", "# T\n\nnew\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked before commit");

    // Let the older look finish and enter the memo while the newer sweep is
    // still parked in flight.
    look_release.send(()).unwrap();
    let _ = look.join().unwrap();
    drop(b.server.registry.domain_cache(&b.ws));

    // Commit the newer sweep: it must keep both `late/x.md` v2 and `late/new.md`.
    sweep_release.send(()).unwrap();
    let (root, _) = sweep.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        root, disk,
        "an older look must not cause a newer sweep to drop edits or files created after the look started"
    );
    assert_ne!(root.0, stale_root);
    assert!(b.conn.read("late/x.md").contains("version two"));
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/new.md"], ["late/x.md"]])
    );
    b.server.shutdown();
}

/// When `enter_unlisted` runs under an open doubt (or `feed::apply` aborts on
/// doubt/overflow/unreadable), `differ` is not absorbed into `memo`, so the
/// unwatched directory must NOT be noted as a concurrent prefix that strips an
/// in-flight sweep's fresher reads.
#[test]
fn an_aborted_apply_after_unwatched_look_must_not_strip_running_sweep() {
    let mut b = bench();
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (arrived_tx, arrived) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), arrived_tx, release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    arrived.recv_timeout(Duration::from_secs(5)).unwrap();

    // Populate `unwatched.looked` with `late/x.md = version two`, then open a
    // doubt before `apply_pending` runs so `differ` is dropped and apply
    // escalates to `Applied::Sweep`.
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    b.feed.rescan(crate::feed::RescanCause::Overflow);
    drop(b.server.registry.domain_cache(&b.ws));

    release.send(()).unwrap();
    let (root, _) = sweep.join().unwrap();
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        root, disk,
        "dropped enter_unlisted diff under open doubt must not strip running sweep"
    );
    assert!(b.conn.read("late/x.md").contains("version two"));
    b.server.shutdown();
}

/// Quiet looks on an empty unwatched directory must not bump `mut_seq` and
/// force a domain-config-changing floor sweep into `Retry` loops until
/// `WouldBlock`.
#[test]
fn quiet_unwatched_dir_look_must_not_livelock_domain_config_sweep() {
    let mut b = bench();
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    assert_eq!(b.conn.docs(), json!([["a/one.md"]]));

    // Edit domain config so `scope_seen != out.scope` on the next floor sweep.
    std::fs::create_dir_all(b.ws.join("meridian")).unwrap();
    write(
        &b.ws,
        "meridian/domain.md",
        "---\nignore:\n  - \"tmp/**\"\n---\n",
    );
    assert_eq!(
        b.feed.cookie_barrier(&b.ws, Duration::from_secs(5)),
        crate::feed::CookieOutcome::Seen
    );
    drop(b.server.registry.domain_cache(&b.ws));

    let (first_arrived_tx, mut arrived_rx) = std::sync::mpsc::channel();
    let (mut release_tx, first_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), first_arrived_tx, first_release_rx));
    let reg_bg = Arc::clone(&b.server.registry);
    let feed_bg = Arc::clone(&b.feed);
    let ws_bg = b.ws.clone();
    let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rounds_bg = Arc::clone(&rounds);
    let driver = std::thread::spawn(move || {
        for round in 0..8 {
            if arrived_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                break;
            }
            rounds_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                feed_bg.cookie_barrier(&ws_bg, Duration::from_secs(5)),
                crate::feed::CookieOutcome::Seen
            );
            drop(reg_bg.domain_cache(&ws_bg));
            if round < 7 {
                let (ntx, nrx) = std::sync::mpsc::channel();
                let (rtx, rrx) = std::sync::mpsc::channel();
                *reg_bg.pause_in_floor_sweep.lock().unwrap() = Some((ws_bg.clone(), ntx, rrx));
                let _ = release_tx.send(());
                arrived_rx = nrx;
                release_tx = rtx;
            } else {
                let _ = release_tx.send(());
            }
        }
    });

    let res = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
    let _ = b
        .server
        .registry
        .pause_in_floor_sweep
        .lock()
        .unwrap()
        .take();
    let _ = driver.join();
    let (root, _) = res.expect("domain config sweep must not livelock under quiet unwatched look");
    assert_eq!(
        rounds.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "quiet unwatched look must commit on attempt 1 with zero retries"
    );
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(root, disk);
    b.server.shutdown();
}

/// Row 1 (P0): an older in-flight floor sweep that read a deleted file under
/// `late/` and commits during `apply_paths_unlocked_inner`'s off-lock disk I/O
/// window (after `late/` was re-armed and its one departure look ran) must NOT
/// leave the deleted file vouched as Trusted.
#[test]
fn row1_sweep_committing_during_feed_apply_does_not_resurrect_rearmed_unwatched_file() {
    let mut b = bench();
    write(&b.ws, "late/ghost.md", "# T\n\nghost\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked after reading late/ghost.md");

    // Delete `late/ghost.md` and re-arm `late/` so only its one departure look
    // sees the deletion.
    std::fs::remove_file(b.ws.join("late/ghost.md")).unwrap();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    until("late/ watch re-armed", || {
        let _ = b
            .feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        b.feed.incomplete_watch_count() == 0
    });

    // Make watched `a/one.md` dirty so `apply_pending_and_lock_inner` takes
    // `Pending::Paths`, and run the final departure look + cookie barrier.
    write(&b.ws, "a/one.md", "# T\n\none updated\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );

    // Park the barrier inside `apply_paths_unlocked_inner` right after
    // `enter_unlisted` drained `unwatched.looked` and dropped `memo`.
    let (apply_arrived_tx, apply_arrived) = std::sync::mpsc::channel();
    let (apply_release, apply_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_feed_apply.lock().unwrap() =
        Some((b.ws.clone(), apply_arrived_tx, apply_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let apply_thread = std::thread::spawn(move || {
        let _memo = reg.domain_cache(&ws);
    });
    apply_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("apply parked off-lock");

    // Release the older sweep so it commits `late/ghost.md` while apply is
    // off-lock, then release the apply thread.
    sweep_release.send(()).unwrap();
    let _ = sweep.join().unwrap();
    apply_release.send(()).unwrap();
    apply_thread.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        b.conn.world(),
        disk.0,
        "older sweep committing during feed apply must not leave deleted late/ghost.md vouched"
    );
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    // Second barrier must stay clean too.
    assert_eq!(b.conn.world(), disk.0);
    b.server.shutdown();
}

/// Row 1 (P0, third wrong-tree case): an older floor sweep walks while live
/// `late/x.md` is briefly deleted, then `late/x.md` returns with identical
/// bytes (so `enter_unlisted` sees agreement with pre-sweep memo). If the
/// sweep commits during `apply_paths_unlocked_inner`, `late/x.md` must NOT
/// vanish from the Trusted memo or SQL rows.
#[test]
fn row1_sweep_committing_during_feed_apply_does_not_drop_recreated_live_file() {
    let mut b = bench();
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked after seeing late/x.md vanished");

    // Recreate `late/x.md` with the exact original bytes and re-arm `late/`.
    write(&b.ws, "late/x.md", "# T\n\nversion one\n");
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    until("late/ watch re-armed", || {
        let _ = b
            .feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        b.feed.incomplete_watch_count() == 0
    });

    write(&b.ws, "a/one.md", "# T\n\none updated\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );

    let (apply_arrived_tx, apply_arrived) = std::sync::mpsc::channel();
    let (apply_release, apply_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_feed_apply.lock().unwrap() =
        Some((b.ws.clone(), apply_arrived_tx, apply_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let apply_thread = std::thread::spawn(move || {
        let _memo = reg.domain_cache(&ws);
    });
    apply_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("apply parked off-lock");

    // Capture a clean FeedAgeMark after `late/` re-armed and `enter_unlisted`
    // drained `unwatched.looked`. When `CommitPathsOutcome::Retry` merges
    // `diff_looked_against_memo` extras into the retry batch, it must advance
    // `unwatched.epochs` so prior marks fall back instead of understating age.
    let mark_before_retry = b.feed.age_mark();

    sweep_release.send(()).unwrap();
    let _ = sweep.join().unwrap();
    apply_release.send(()).unwrap();
    apply_thread.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        b.conn.world(),
        disk.0,
        "live late/x.md recreated with identical bytes must not vanish after older sweep commits during apply"
    );
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));

    write(&b.ws, "a/one.md", "# T\n\none updated again\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert_eq!(
        b.feed.first_change_since(mark_before_retry),
        None,
        "CommitPathsOutcome::Retry merging diff_looked_against_memo extras must bump unwatched epoch"
    );
    b.server.shutdown();
}

/// Row 1 (P0, `PendingRollback` on `WouldBlock`): when a bounded apply
/// (`door_observation_probe` / `apply_pending_and_lock_memo`) expires with
/// `WouldBlock` after `enter_unlisted` drained `unwatched.looked`, rollback
/// must restore `unwatched.looked` so the next barrier reconciles any older
/// sweep that committed in the meantime.
#[test]
fn row1_wouldblock_rollback_preserves_unwatched_looked_for_next_barrier() {
    let mut b = bench();
    let cache_arc = b.server.registry.domain_cache(&b.ws);
    write(&b.ws, "late/ghost.md", "# T\n\nghost\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked after reading late/ghost.md");

    std::fs::remove_file(b.ws.join("late/ghost.md")).unwrap();
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    until("late/ watch re-armed", || {
        let _ = b
            .feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        b.feed.incomplete_watch_count() == 0
    });

    write(&b.ws, "a/one.md", "# T\n\none updated\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );

    // Park a bounded apply off-lock, hold the cache mutex so its re-lock times
    // out with `WouldBlock`, then release the older sweep.
    let (apply_arrived_tx, apply_arrived) = std::sync::mpsc::channel();
    let (apply_release, apply_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_feed_apply.lock().unwrap() =
        Some((b.ws.clone(), apply_arrived_tx, apply_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let probe_cache = Arc::clone(&cache_arc);
    let probe_thread = std::thread::spawn(move || {
        reg.door_observation_probe(&ws, &probe_cache, Duration::from_millis(80))
    });
    apply_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("bounded probe parked off-lock");

    // Hold the cache mutex long enough for the bounded re-lock to hit WouldBlock.
    let guard = cache_arc.lock().unwrap();
    apply_release.send(()).unwrap();
    let probe = probe_thread.join().unwrap();
    assert_eq!(probe, crate::registry::VouchedProbe::Unproven);
    drop(guard);

    // Now the older sweep commits `late/ghost.md` as Trusted.
    sweep_release.send(()).unwrap();
    let _ = sweep.join().unwrap();

    // The next barrier MUST see the restored `unwatched.looked` and remove
    // `late/ghost.md` even though `late/` was already re-armed.
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        b.conn.world(),
        disk.0,
        "WouldBlock rollback must restore unwatched.looked so next barrier removes late/ghost.md"
    );
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/x.md"]]));
    b.server.shutdown();
}

/// Row 2 (P0): a scope-widening floor sweep that walks an empty unwatched
/// directory `late/` before `late/new.md` arrives and a concurrent unwatched
/// look runs (filtered out under `old_scope`, leaving `mut_seq` unchanged)
/// must NOT commit the widened scope as `Trusted` without `late/new.md`.
#[test]
fn row2_scope_widening_sweep_with_concurrent_unwatched_prefix_does_not_drop_new_file() {
    let mut b = bench_on(|ws| {
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(
            ws.join("meridian/domain.md"),
            "---\nignore:\n  - \"late/**\"\n---\n",
        )
        .unwrap();
    });
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["meridian/domain.md"]]));

    // Widen scope to admit `late/**`, flush the config change into a pending
    // DomainConfig loss, and start the scope-changing sweep while `late/` is
    // empty.
    write(&b.ws, "meridian/domain.md", "---\nignore: []\n---\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    drop(b.server.registry.domain_cache(&b.ws));

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("scope-widening sweep parked after walking empty late/");

    // `late/new.md` arrives and `late/` is re-armed; its one departure look
    // runs while `memo.overlay_scope()` is still `old_scope`, so `late/new.md`
    // is filtered out and only the prefix note on `late` runs.
    write(&b.ws, "late/new.md", "# T\n\nnew\n");
    b.feed.set_fail_adds_max_watches(false);
    b.feed.set_rearm_every(Duration::ZERO);
    until("late/ watch re-armed", || {
        let _ = b
            .feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        b.feed.incomplete_watch_count() == 0
    });
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    drop(b.server.registry.domain_cache(&b.ws));

    sweep_release.send(()).unwrap();
    let _ = sweep.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        b.conn.world(),
        disk.0,
        "scope-widening sweep that met a noted prefix must stay Untrusted so the next observation sees late/new.md"
    );
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/new.md"], ["meridian/domain.md"]])
    );
    b.server.shutdown();
}

/// Row 3 (P1): when an unwatched-directory look `L` and an unlocked floor sweep
/// `S` overlap (`L.started_at <= S.started_order < L.finished_at`), `S` may
/// read a transient deleted file that `L` then observes absent. `S` must keep
/// any newer writes `L` missed AND leave `guard_currency` `Untrusted`
/// (`pending_losses() > 0`) rather than committing the phantom file as Trusted.
#[test]
fn row3_overlapping_unwatched_look_and_sweep_does_not_commit_phantom_file_as_trusted() {
    let mut b = bench();

    // Park a look on `late/` right after `started_at` is stamped and before
    // `read_dir` runs.
    let (look_arrived_tx, look_arrived) = std::sync::mpsc::channel();
    let (look_release, look_release_rx) = std::sync::mpsc::channel();
    b.feed
        .set_pause_before_read_dir(look_arrived_tx, look_release_rx);
    let feed = Arc::clone(&b.feed);
    let ws = b.ws.clone();
    let look =
        std::thread::spawn(move || feed.cookie_barrier(&ws, crate::registry::DOOR_COOKIE_TIMEOUT));
    look_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("look parked after started_at and before read_dir");

    // While the look is mid-flight, create `late/ghost.md` and `late/keep.md`,
    // open a doubt, and run a floor sweep (`S.started_order > L.started_at`)
    // that reads both and parks before commit.
    write(&b.ws, "late/ghost.md", "# T\n\nghost\n");
    write(&b.ws, "late/keep.md", "# T\n\nkeep\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked after reading late/ghost.md and late/keep.md");

    // Delete `late/ghost.md` before the look executes `read_dir`.
    std::fs::remove_file(b.ws.join("late/ghost.md")).unwrap();

    // Release the look: it reads `late/` (seeing `late/keep.md` and NO
    // `late/ghost.md`), finishes (`L.finished_at > S.started_order`), and
    // applies into `memo`.
    look_release.send(()).unwrap();
    assert_eq!(look.join().unwrap(), crate::feed::CookieOutcome::Seen);
    drop(b.server.registry.domain_cache(&b.ws));

    // Release the sweep: it commits while overlapping `L`.
    sweep_release.send(()).unwrap();
    let _ = sweep.join().unwrap();

    // `guard_currency` must stay `Untrusted` (`pending_losses() > 0`) so no
    // caller vouches phantom `late/ghost.md` as Trusted, AND `late/keep.md`
    // must be retained in the memo.
    let cache = b.server.registry.domain_cache(&b.ws);
    let mut memo = cache.lock().unwrap();
    assert!(
        memo.pending_losses() > 0,
        "overlapping look [started_at, finished_at] and sweep must leave memo Untrusted, not Trusted with phantom late/ghost.md"
    );
    assert!(
        memo.fold_at(Path::new("late/keep.md")).is_ok(),
        "overlapping sweep must keep newer live reads like late/keep.md"
    );
    drop(memo);

    // A subsequent observation settles to disk truth (no ghost, keeps keep.md).
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(b.conn.world(), disk.0);
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/keep.md"], ["late/x.md"]])
    );
    b.server.shutdown();
}

/// R2 P1 (`unwatched.rs:319-323`): an incomplete unwatched-directory look whose
/// `listing.shut` is non-empty (e.g. `EACCES`/`EMFILE` while listing `late/`)
/// must NOT call `note_concurrent_prefix_window` and suppress an in-flight floor
/// sweep's complete reads under `late/`, nor let that sweep vouch `Trusted`
/// without `late/new.md`.
#[cfg(unix)]
#[test]
fn r2_p1_shut_unwatched_look_does_not_suppress_in_flight_floor_sweep() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let mut b = bench();
    // Warm the memo with `late/` containing only an empty `late/sub/` so an
    // incomplete shut listing of `late/` (`shut = {"late/sub"}`, empty `files`)
    // yields `differ.is_empty()` and reaches `Pending::Clean` -> `note_prefixes`.
    std::fs::remove_file(b.ws.join("late/x.md")).unwrap();
    let sub_dir = b.ws.join("late/sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let empty_disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(b.conn.world(), empty_disk.0);

    // Prime `before.shut = {"late/sub"}` via Look 1 so Look 2's repeated
    // `EACCES` on `late/sub` (inside unwatched `late/`, so no watched-parent
    // metadata event fires) keeps `doubt == None` and reaches `note_prefixes`.
    let restore = RestoreMode(sub_dir.clone());
    std::fs::set_permissions(&sub_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&sub_dir).is_ok() {
        // Running as root (DAC bypassed): cannot trigger EACCES; clean up.
        drop(restore);
        b.server.shutdown();
        return;
    }
    let _ = b
        .feed
        .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
    drop(b.server.registry.domain_cache(&b.ws));

    // Temporarily open `late/sub`, create `late/sub/secret.md`, and run an
    // unlocked floor sweep that walks it and parks before commit.
    std::fs::set_permissions(&sub_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&b.ws, "late/sub/secret.md", "# T\n\nsecret\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sweep_arrived_tx, sweep_arrived) = std::sync::mpsc::channel();
    let (sweep_release, sweep_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sweep_arrived_tx, sweep_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sweep_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("sweep parked after walking late/sub/secret.md");

    // Shut `late/sub` again while the sweep is parked, then run Look 2.
    std::fs::set_permissions(&sub_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    drop(b.server.registry.domain_cache(&b.ws));

    // Restore permissions and let the parked floor sweep commit.
    drop(restore);
    sweep_release.send(()).unwrap();
    let (root, _) = sweep.join().unwrap();

    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        root, disk,
        "incomplete shut unwatched look must not suppress in-flight floor sweep reads of late/sub/secret.md"
    );
    let cache = b.server.registry.domain_cache(&b.ws);
    let memo = cache.lock().unwrap();
    assert!(
        memo.pending_losses() > 0,
        "incomplete shut unwatched look racing an in-flight floor sweep must leave guard currency Untrusted"
    );
    drop(memo);
    assert_eq!(b.conn.docs(), json!([["a/one.md"], ["late/sub/secret.md"]]));
    b.server.shutdown();
}

/// PR #675 R1 P1 #2 (`unwatched.rs:321-325`): with NO sweep in flight, a
/// repeated shut listing on an empty subdir (`late/closed`, so `differ` is
/// empty and `before.shut` skips `enter_shut`) must still note
/// `unwatched-look-shut` and leave guard currency `Untrusted`.
#[cfg(unix)]
#[test]
fn r2_p1_shut_unwatched_look_marks_untrusted_without_in_flight_sweep() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let b = bench();
    let closed_dir = b.ws.join("late/closed");
    std::fs::create_dir_all(&closed_dir).unwrap();
    let restore = RestoreMode(closed_dir.clone());
    std::fs::set_permissions(&closed_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&closed_dir).is_ok() {
        drop(restore);
        b.server.shutdown();
        return;
    }
    let _ = b
        .feed
        .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
    // Briefly open `late/closed` so `currency_refresh` absorbs pending losses
    // without running another unwatched look (leaving `before.shut` primed).
    std::fs::set_permissions(&closed_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    {
        let cache = b.server.registry.domain_cache(&b.ws);
        let memo = cache.lock().unwrap();
        assert_eq!(memo.pending_losses(), 0);
    }
    std::fs::set_permissions(&closed_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    {
        let cache = b.server.registry.domain_cache(&b.ws);
        let memo = cache.lock().unwrap();
        assert!(
            memo.pending_losses() > 0,
            "shut unwatched look without an in-flight sweep must still mark guard currency Untrusted"
        );
    }
    drop(restore);
    b.server.shutdown();
}

/// PR #675 R2 P1 (`unwatched.rs:321-324`): a custom-ignored unreadable
/// directory under an unwatched subtree (`meridian/domain.md` `ignore` rule
/// prunes it via `domain.prunes_dir`) must NOT cause `UnwatchedLooked::note_prefixes`
/// to mark `unwatched-look-shut` on every subsequent look and defeat O(1) vouching.
#[cfg(unix)]
#[test]
fn r2_p1_ignored_shut_unwatched_dir_keeps_vouching_without_sweep() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let b = bench();
    let ignored_dir = b.ws.join("late/ignored");
    std::fs::create_dir_all(&ignored_dir).unwrap();
    std::fs::create_dir_all(b.ws.join("meridian")).unwrap();
    write(
        &b.ws,
        "meridian/domain.md",
        "---\nignore:\n  - \"late/ignored/**\"\n---\n",
    );
    write(&b.ws, "late/ignored/hidden.md", "# Hidden\n");

    let restore = RestoreMode(ignored_dir.clone());
    std::fs::set_permissions(&ignored_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&ignored_dir).is_ok() {
        drop(restore);
        b.server.shutdown();
        return;
    }

    // Look 1 primes `before.shut = {"late/ignored"}` and triggers one sweep;
    // `walk_tree` prunes `late/ignored`, so the sweep succeeds cleanly while
    // `late/ignored` remains `0o000`.
    let _ = b
        .feed
        .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT);
    let (vouched_root, _) = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    assert!(
        b.server.registry.vouched_quiet(&b.ws, &vouched_root),
        "baseline after sweep over ignored shut dir must vouch Trusted"
    );

    // Look 2 hits `before.shut` (`CookieOutcome::Seen`) and runs `note_prefixes`.
    // Because `late/ignored` is pruned by `domain.prunes_dir`, `vouched_quiet`
    // must still vouch `Trusted` without forcing another floor sweep.
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(
        b.server.registry.vouched_quiet(&b.ws, &vouched_root),
        "second look over custom-ignored unreadable dir must keep vouching without a sweep"
    );
    {
        let cache = b.server.registry.domain_cache(&b.ws);
        let memo = cache.lock().unwrap();
        assert_eq!(memo.pending_losses(), 0);
    }

    drop(restore);
    b.server.shutdown();
}

/// PR #672 R3 P0 (`crates/registry/src/registry.rs:1621-1636`):
/// `enter_unlisted(&mut memo)` MUST run before `feed.take()` so unwatched
/// directory diffs are applied in `ApplyMode::NonCollapsing` as well as
/// `Full`, while an already-queued collapsing `Pending::All` is refused
/// before draining `unwatched.looked`.
#[test]
fn r3_p0_noncollapsing_applies_unwatched_edit_and_preserves_looked_on_doubt() {
    let b = bench();
    let ws_root = fs::WorkspaceRoot(b.ws.clone());
    let ring = b.server.registry.ring(&b.ws);
    ring.prime_beside(&ws_root, &b.server.registry).unwrap();

    // Part 1: edit in unwatched dir `late/x.md`, populate `unwatched.looked`
    // via a clean barrier, then call `existing_patched_cache_within`
    // (`ApplyMode::NonCollapsing`): the memo root must advance to disk.
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    let expected_v2 = fs::domain_snapshot(&ws_root).unwrap().1;
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(b.feed.has_unwatched_looked());
    let cache = b
        .server
        .registry
        .existing_patched_cache_within(&b.ws, &ring, Duration::from_secs(2))
        .expect("NonCollapsing must apply non-collapsing unwatched diff");
    let actual_v2 = cache.lock().unwrap().overlay_root().unwrap();
    assert_eq!(
        actual_v2, expected_v2,
        "NonCollapsing must advance memo root to disk for unwatched-dir edit"
    );

    // Part 2: edit `late/x.md` again, populate `unwatched.looked`, then queue
    // a collapsing `Pending::All` doubt: `NonCollapsing` must refuse
    // `WouldBlock` WITHOUT draining `unwatched.looked`.
    write(&b.ws, "late/x.md", "# T\n\nversion three\n");
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(b.feed.has_unwatched_looked());
    b.feed.rescan(crate::feed::RescanCause::Overflow);
    let err = b
        .server
        .registry
        .existing_patched_cache_within(&b.ws, &ring, Duration::from_secs(2))
        .expect_err("NonCollapsing must refuse queued Pending::All");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        b.feed.has_unwatched_looked(),
        "NonCollapsing refusal on queued doubt must not drain unwatched.looked"
    );

    b.server.shutdown();
}

/// `door_observation_probe`'s `ProbeOutcome::LookTimedOut` arm runs under
/// `.meridian/write.lock` and must never execute `Rung::Rebaseline` on a queued
/// `Pending::All(InstanceChange)`. It must requeue `Pending::All` intact and
/// return `LookTimedOut` without bumping `memo.instance_id()`.
#[test]
fn door_observation_probe_look_timed_out_refuses_pending_all_rebaseline_and_requeues() {
    let b = bench();
    for i in 0..8 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    let cache = b.server.registry.domain_cache(&b.ws);
    let instance_id = cache.lock().unwrap().instance_id();

    // Park the unwatched look right after the cookie is sighted and BEFORE
    // `look_at_unwatched` returns; queue `Pending::All(InstanceChange)` while
    // parked and let the 500 ms probe budget expire so `cookie_probe_outcome`
    // returns `ProbeOutcome::LookTimedOut` with `Pending::All(InstanceChange)`
    // queued for `door_observation_probe`'s `LookTimedOut` arm.
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    b.feed.set_pause_before_read_dir(arrived_tx, release_rx);

    let probe = std::thread::scope(|s| {
        let reg_ref = &b.server.registry;
        let ws_ref = &b.ws;
        let cache_ref = &cache;
        let handle = s.spawn(move || {
            reg_ref.door_observation_probe(ws_ref, cache_ref, Duration::from_millis(500))
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unwatched look must park after cookie sighting");
        b.feed.rescan(crate::feed::RescanCause::InstanceChange);
        std::thread::sleep(Duration::from_millis(600));
        let _ = release_tx.send(());
        handle.join().unwrap()
    });

    assert!(
        matches!(probe, crate::registry::VouchedProbe::LookTimedOut),
        "expected LookTimedOut on slow unwatched look (got {probe:?})"
    );
    assert_eq!(
        cache.lock().unwrap().instance_id(),
        instance_id,
        "LookTimedOut arm must not run Rung::Rebaseline under write.lock"
    );
    assert!(
        matches!(
            b.feed.take(),
            crate::feed::Pending::All(crate::feed::RescanCause::InstanceChange)
        ),
        "Pending::All(InstanceChange) must stay requeued after LookTimedOut"
    );

    b.server.shutdown();
}

/// Round 11 Row 5 guard: when `apply_pending_and_lock_inner` runs
/// `enter_unlisted` and drops `Mutex<DomainCache>` before `commit_paths_apply`,
/// an in-flight floor sweep committing during that off-lock window must NOT
/// skip unseen files under the unwatched prefix and commit `Trusted` omitting them.
#[test]
fn offlock_r11_row5_enter_unlisted_dropped_lock_does_not_hide_file_from_inflight_sweep() {
    let mut b = bench();
    write(&b.ws, "late/new.md", "# T\n\nbrand new unwatched\n");
    b.feed.rescan(crate::feed::RescanCause::MissedEvent);

    let (sw_arrived_tx, sw_arrived) = std::sync::mpsc::channel();
    let (sw_release_tx, sw_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sw_arrived_tx, sw_release_rx));
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let sweep = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    sw_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("floor sweep parked after reading late/new.md");

    // Populate unwatched.looked while the floor sweep is parked (doubt is now clear).
    assert_eq!(
        b.feed
            .cookie_barrier(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT),
        crate::feed::CookieOutcome::Seen
    );
    assert!(b.feed.has_unwatched_looked());

    // Park apply_pending_and_lock_inner AFTER enter_unlisted dropped Mutex<DomainCache>
    // and BEFORE commit_paths_apply.
    let (ap_arrived_tx, ap_arrived) = std::sync::mpsc::channel();
    let (ap_release_tx, ap_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_feed_apply.lock().unwrap() =
        Some((b.ws.clone(), ap_arrived_tx, ap_release_rx));
    let reg2 = Arc::clone(&b.server.registry);
    let ws2 = b.ws.clone();
    let apply_thread = std::thread::spawn(move || {
        let _ = reg2.domain_cache(&ws2);
    });
    ap_arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("apply_paths_unlocked_inner parked after enter_unlisted dropped memo lock");

    // Release the in-flight floor sweep WHILE apply is still off-lock.
    let _ = sw_release_tx.send(());
    let (sweep_root, _) = sweep.join().unwrap();
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    let _ = ap_release_tx.send(());
    apply_thread.join().unwrap();

    assert_eq!(
        sweep_root, disk,
        "in-flight floor sweep must not omit late/new.md while apply is off-lock after enter_unlisted"
    );
    assert_eq!(
        b.conn.docs(),
        json!([["a/one.md"], ["late/new.md"], ["late/x.md"]])
    );
    b.server.shutdown();
}

fn flock_hold_door_stats(ledger: &timing::op::Ledger) -> (u64, u32) {
    for token in ledger.render().split_whitespace() {
        if let Some(val) = token.strip_prefix("flock.hold.door=") {
            return match val.split_once('x') {
                Some((us, count)) => (
                    us.parse::<u64>().unwrap_or(0),
                    count.parse::<u32>().unwrap_or(0),
                ),
                None => (val.parse::<u64>().unwrap_or(0), 1),
            };
        }
    }
    (0, 0)
}

/// PR #714 R1 P1 #1 (`registry.rs:8978-8995`): when `feed.cookie_probe_outcome`
/// hits `ProbeOutcome::LookTimedOut` while a concurrent reader/writer briefly
/// holds `Mutex<DomainCache>`, `door_observation_probe` must NOT fold
/// zero-budget `WouldBlock` contention into `VouchedProbe::Unproven`.
#[test]
fn remove_look_timeout_under_memo_contention_switches_off_vouching_after_one_stall() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut b = bench();
    for i in 0..6 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    write(&b.ws, "a/two.md", "# T\n\ntwo\n");
    let read_ans = b.conn.call(&json!({"op": "read", "path": "a/two.md"}));
    assert_eq!(read_ans["ok"], true, "{read_ans}");
    let toc_rev = read_ans["body"]["file_rev"].as_str().unwrap().to_owned();
    let (cache, _) = b.server.registry.published_memo(&b.ws).unwrap();

    // 6 dirs * 80 ms = 480 ms > DETECT_CADENCE (250 ms) => LookTimedOut under write.lock.
    b.feed.set_look_dir_delay(Some(Duration::from_millis(80)));
    let args = wire_serve::write::RemoveArgs {
        id: None,
        path: wire::Path("a/two.md".to_owned()),
        actor: None,
        now: None,
        if_root: None,
        if_file_rev: Some(wire::NodeRev(toc_rev)),
        dry: false,
    };
    let ledger = timing::op::begin();
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut prev_hold_us = 0u64;
    let mut holds_ms: Vec<(usize, u64)> = Vec::new();
    let mut holder: Option<std::thread::JoinHandle<()>> = None;

    let res = crate::remove_op::serve_inner_until(
        &b.server.registry,
        &b.ws,
        &args,
        Some(Instant::now() + Duration::from_secs(12)),
        |attempt, _| {
            attempts.fetch_add(1, Ordering::SeqCst);
            if attempt > 0 {
                let (cur_us, _) = flock_hold_door_stats(&ledger);
                holds_ms.push((attempt - 1, cur_us.saturating_sub(prev_hold_us) / 1000));
                prev_hold_us = cur_us;
            }
            if let Some(h) = holder.take() {
                h.join().unwrap();
            }
            if attempt == 0 {
                let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                b.feed.set_pause_before_read_dir(arrived_tx, release_rx);
                let ws_root = fs::WorkspaceRoot(b.ws.clone());
                let cache_clone = Arc::clone(&cache);
                holder = Some(std::thread::spawn(move || {
                    arrived_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("attempt 0 must enter look_at_unwatched under write.lock");
                    // Hold `Mutex<DomainCache>` across the `LookTimedOut` return so
                    // zero-budget lock attempts hit `WouldBlock`. Poll `WriteLock::holder`
                    // (in-memory table; never calls `flock`) until attempt 0 releases
                    // `write.lock` on `DriftRetry`.
                    let _guard = cache_clone.lock().unwrap();
                    let _ = release_tx.send(());
                    let wait_until = Instant::now() + Duration::from_secs(3);
                    while fs::WriteLock::holder(&ws_root).is_some() && Instant::now() < wait_until {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }));
            }
        },
    );
    if let Some(h) = holder.take() {
        h.join().unwrap();
    }
    b.feed.set_look_dir_delay(None);

    let total_attempts = attempts.load(Ordering::SeqCst);
    let (total_micros, hold_count) = flock_hold_door_stats(&ledger);
    if total_attempts > 0 {
        holds_ms.push((
            total_attempts - 1,
            total_micros.saturating_sub(prev_hold_us) / 1000,
        ));
    }
    let total_hold_ms = total_micros / 1000;
    eprintln!(
        "MEASURE remove_look_timeout_under_memo_contention: attempts={total_attempts} \
         hold_count={hold_count} holds_ms={holds_ms:?} total_hold_ms={total_hold_ms}"
    );
    res.expect("remove should succeed once attempt 1 switches off vouching");
    assert!(
        total_attempts <= 2,
        "LookTimedOut under Mutex<DomainCache> contention must set saw_look_timeout on attempt 0 \
         so attempt 1 switches to off-lock refreshed() (got attempts={total_attempts}, \
         hold_count={hold_count}, holds_ms={holds_ms:?}, total_hold_ms={total_hold_ms}ms)"
    );
    assert!(
        hold_count <= 2,
        "expected at most 2 write.lock holds (got hold_count={hold_count}, \
         holds_ms={holds_ms:?}, total_hold_ms={total_hold_ms}ms)"
    );
    b.server.shutdown();
}

/// Regression for the PR #647 `unwatched-look-overlapped-sweep` cascade
/// (Case 12): when an overflow opens an `Untrusted` memo alongside an unwatched
/// directory whose look takes ~200–400 ms, concurrent readers, write doors, and
/// the subscriber's detect probe must NOT chain back-to-back overlapping looks
/// and floor sweeps (5–10 sweeps and multi-second sub-feed stalls).
#[test]
#[allow(clippy::too_many_lines)]
fn unwatched_look_sweep_cascade_does_not_chain_sweeps_or_stall_sub_feed() {
    let b = bench();
    for i in 0..4 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    // Warm the memo with the extra subdirs.
    let _ = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();

    // Attach a subscriber so WorkspaceRing::cycle is actively ticking every 250 ms.
    let stream = UnixStream::connect(b.server.socket_path()).unwrap();
    let mut sub = Conn {
        writer: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
    };
    let hello = sub.call(&json!({
        "op": "hello", "proto": 1, "contract": "v3", "workspace": b.ws.to_str().unwrap(),
    }));
    assert_eq!(hello["ok"], true, "{hello}");
    let ack = sub.call(&json!({"op": "sub"}));
    assert_eq!(ack["ok"], true, "sub ack: {ack}");
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    // 5 dirs (`late` + `late/d0..d3`) * 45 ms ~= 225 ms per unwatched look.
    b.feed.set_look_dir_delay(Some(Duration::from_millis(45)));
    std::thread::sleep(Duration::from_millis(300));

    let cache = b.server.registry.domain_cache(&b.ws);
    let (sweeps_before, losses_before) = {
        let memo = cache.lock().unwrap();
        (memo.sweeps(), memo.feed_gen().losses())
    };

    // Start one look while memo is still Trusted (simulating an in-flight
    // reader/detect look when an overflow arrives), then trigger Overflow and
    // write edits in the unwatched directory.
    let (look_arrived_tx, look_arrived_rx) = std::sync::mpsc::channel();
    let (look_release_tx, look_release_rx) = std::sync::mpsc::channel();
    b.feed
        .set_pause_before_read_dir(look_arrived_tx, look_release_rx);
    let feed_bg = Arc::clone(&b.feed);
    let reg_init = Arc::clone(&b.server.registry);
    let ws_bg = b.ws.clone();
    let initial_look = std::thread::spawn(move || {
        let out = feed_bg.cookie_barrier(&ws_bg, crate::registry::DOOR_COOKIE_TIMEOUT);
        // Apply the completed look into the resident memo (as currency_pass /
        // door_observation do), noting its `[started_at, finished_at]` window
        // while Sweep 1 is still in flight.
        drop(reg_init.domain_cache(&ws_bg));
        out
    });
    look_arrived_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("initial look parked before read_dir");

    let edited_at = Instant::now();
    write(&b.ws, "late/x.md", "# T\n\nversion two\n");
    write(&b.ws, "late/new.md", "# T\n\nbrand new\n");
    b.feed.rescan(crate::feed::RescanCause::Overflow);

    // Simulate a realistic ~500 ms corpus floor walk across consecutive sweeps
    // (as in Case 12's 350–980 ms floor sweeps) using `pause_in_floor_sweep`.
    let (sw_arrived_tx, mut sw_arrived_rx) = std::sync::mpsc::channel();
    let (mut sw_release_tx, sw_release_rx) = std::sync::mpsc::channel();
    *b.server.registry.pause_in_floor_sweep.lock().unwrap() =
        Some((b.ws.clone(), sw_arrived_tx, sw_release_rx));
    let reg_sw = Arc::clone(&b.server.registry);
    let ws_sw = b.ws.clone();
    let stop_pacer = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_pacer_bg = Arc::clone(&stop_pacer);
    let sweep_pacer = std::thread::spawn(move || {
        while !stop_pacer_bg.load(std::sync::atomic::Ordering::Acquire) {
            match sw_arrived_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => {
                    let (ntx, nrx) = std::sync::mpsc::channel();
                    let (rtx, rrx) = std::sync::mpsc::channel();
                    *reg_sw.pause_in_floor_sweep.lock().unwrap() = Some((ws_sw.clone(), ntx, rrx));
                    std::thread::sleep(Duration::from_millis(500));
                    let _ = sw_release_tx.send(());
                    sw_arrived_rx = nrx;
                    sw_release_tx = rtx;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = reg_sw.pause_in_floor_sweep.lock().unwrap().take();
        let _ = sw_release_tx.send(());
    });

    let mut handles = Vec::new();
    // Caller 1 (`t_sw`) starts the first floor sweep (taking Overflow).
    let sw_handle = {
        let reg = Arc::clone(&b.server.registry);
        let ws = b.ws.clone();
        std::thread::spawn(move || {
            reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
                .unwrap()
        })
    };
    // Let Caller 1 enter the floor sweep before releasing the initial look so
    // `initial_look` overlaps Sweep 1.
    std::thread::sleep(Duration::from_millis(60));
    look_release_tx.send(()).unwrap();
    let _ = initial_look.join().unwrap();

    // Caller 2 (`t_r`, concurrent reader during the sweep, as in Case 12).
    {
        let reg = Arc::clone(&b.server.registry);
        let ws = b.ws.clone();
        handles.push(std::thread::spawn(move || {
            let _ = reg
                .currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
                .unwrap();
        }));
    }

    // Wait for Caller 1 (`t_sw`) to finish, then run post-sweep callers
    // (read + write door + read, matching Case 12's `read0`, `write_b`, `p0`).
    let _ = sw_handle.join().unwrap();
    for h in handles {
        h.join().unwrap();
    }
    let (_, vouched_after_1) = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    let _ = b
        .server
        .registry
        .door_observation(&b.ws, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    let (_, vouched_after_2) = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    assert!(
        vouched_after_1 && vouched_after_2,
        "post-sweep readers must vouch instead of cascading into Untrusted floor sweeps \
         (vouched_after_1={vouched_after_1}, vouched_after_2={vouched_after_2})"
    );
    stop_pacer.store(true, std::sync::atomic::Ordering::Release);
    sweep_pacer.join().unwrap();

    // Read subscriber frames until `late/new.md` is announced.
    let mut saw_new = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let mut line = String::new();
        match sub.reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.contains("late/new.md") {
                    saw_new = true;
                    break;
                }
            }
        }
    }
    let sub_delay = edited_at.elapsed();
    b.feed.set_look_dir_delay(None);

    let (sweeps_after, losses_after, pending_losses) = {
        let memo = cache.lock().unwrap();
        (
            memo.sweeps(),
            memo.feed_gen().losses(),
            memo.pending_losses(),
        )
    };
    let sweeps_delta = sweeps_after.saturating_sub(sweeps_before);
    // Overflow itself records 2 losses (collapse + take); anything beyond 2
    // is a cascaded `unwatched-look-overlapped-sweep` loss.
    let total_losses_delta = losses_after.saturating_sub(losses_before);
    let extra_losses = total_losses_delta.saturating_sub(2);
    eprintln!(
        "MEASURE unwatched_look_sweep_cascade: sweeps_delta={sweeps_delta} \
         total_losses_delta={total_losses_delta} extra_losses={extra_losses} \
         pending_losses={pending_losses} saw_new={saw_new} sub_ms={}",
        sub_delay.as_millis()
    );
    assert!(
        saw_new,
        "subscriber must hear late/new.md promptly (waited {sub_delay:?}, sweeps={sweeps_delta}, extra_losses={extra_losses})"
    );
    assert_eq!(
        extra_losses, 0,
        "overlapping look that agrees with sweep + Untrusted callers must not trigger unwatched-look-overlapped-sweep cascade (sweeps={sweeps_delta}, total_losses={total_losses_delta})"
    );
    assert_eq!(
        pending_losses, 0,
        "memo must settle to Trusted after the sweep completes"
    );
    assert!(
        sweeps_delta <= 2,
        "cascade threw away too many floor sweeps: sweeps_delta={sweeps_delta}, extra_losses={extra_losses}"
    );
    assert!(
        sub_delay < Duration::from_secs(4),
        "sub feed stalled too long: {sub_delay:?} (sweeps={sweeps_delta}, extra_losses={extra_losses})"
    );
    b.server.shutdown();
}

/// When `memo` is already `Untrusted` (`pending_losses() > 0`, no open doubt),
/// `door_observation_probe` must return `VouchedProbe::Unproven` immediately
/// without running a slow `look_at_unwatched`, and if `memo` transitions back
/// to `Trusted` while a caller skipped its initial barrier, that caller must
/// run a real cookie barrier + unwatched look before vouching.
#[test]
fn untrusted_memo_skips_redundant_unwatched_look_and_rechecks_on_recovery() {
    let b = bench();
    for i in 0..3 {
        std::fs::create_dir(b.ws.join(format!("late/d{i}"))).unwrap();
        write(&b.ws, &format!("late/d{i}/x.md"), &format!("# T\n\n{i}\n"));
    }
    let _ = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();

    // 4 dirs * 60 ms = ~240 ms per unwatched look.
    b.feed.set_look_dir_delay(Some(Duration::from_millis(60)));
    let cache = b.server.registry.domain_cache(&b.ws);

    // Put memo into Untrusted (pending_losses == 1, s.doubt == None).
    cache.lock().unwrap().feed_gen().note_loss("test-untrusted");

    // 1. `door_observation_probe` must return Unproven immediately without
    // paying the ~240 ms `look_at_unwatched`.
    let t0 = Instant::now();
    let probe = b.server.registry.door_observation_probe(
        &b.ws,
        &cache,
        crate::registry::DOOR_COOKIE_TIMEOUT,
    );
    let probe_elapsed = t0.elapsed();
    assert_eq!(probe, crate::registry::VouchedProbe::Unproven);
    assert!(
        probe_elapsed < Duration::from_millis(120),
        "door_observation_probe on Untrusted memo must not run a 240 ms unwatched look (took {probe_elapsed:?})"
    );

    // 2. `currency_refresh` recovers to Trusted in a single sweep without
    // paying the wasted pre-sweep unwatched look.
    let sweeps_before = cache.lock().unwrap().sweeps();
    let (root, vouched) = b
        .server
        .registry
        .currency_refresh(&b.ws, crate::registry::DOOR_COOKIE_TIMEOUT)
        .unwrap();
    assert!(!vouched);
    assert_eq!(cache.lock().unwrap().sweeps(), sweeps_before + 1);
    assert_eq!(cache.lock().unwrap().pending_losses(), 0);
    let disk = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(root, disk);

    // 3. Recovery race: memo is Untrusted when caller enters and skips the
    // initial barrier, then turns Trusted before caller reaches apply, and an
    // unwatched edit lands right after recovery. The caller must run a real
    // barrier before vouching and observe the new unwatched file.
    cache.lock().unwrap().feed_gen().note_loss("test-race");
    let apply_hold = b.feed.lock_apply(None).unwrap();
    let reg = Arc::clone(&b.server.registry);
    let ws = b.ws.clone();
    let racing = std::thread::spawn(move || {
        reg.currency_refresh(&ws, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap()
    });
    // Wait briefly so `racing` passes the Untrusted pre-check and blocks on
    // `feed.lock_apply`.
    std::thread::sleep(Duration::from_millis(60));
    // Complete a floor sweep so memo becomes Trusted, then write a brand new
    // file in unwatched `late/` before releasing `apply_gate`.
    let scope = fs::domain::Scope::load(&fs::WorkspaceRoot(b.ws.clone())).unwrap();
    let out = cache
        .lock()
        .unwrap()
        .prepare_root_sweep(&fs::WorkspaceRoot(b.ws.clone()), scope)
        .run(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap();
    assert!(matches!(
        cache.lock().unwrap().try_commit_root_sweep(out).unwrap(),
        fs::SweepCommit::Committed(_)
    ));
    assert_eq!(cache.lock().unwrap().pending_losses(), 0);
    write(&b.ws, "late/after_recovery.md", "# T\n\nafter recovery\n");
    drop(apply_hold);

    let (raced_root, _) = racing.join().unwrap();
    b.feed.set_look_dir_delay(None);
    let disk_after = fs::domain_snapshot(&fs::WorkspaceRoot(b.ws.clone()))
        .unwrap()
        .1;
    assert_eq!(
        raced_root, disk_after,
        "caller that skipped initial barrier while Untrusted must run a real barrier before vouching once memo turns Trusted"
    );
    b.server.shutdown();
}
