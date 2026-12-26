//! Integration tests for CLI write retry on `workspace_busy` and engine
//! refused-write logging (card `cli-write-retries-busy`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

mod common;

fn mrd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mrd")
}

const DOC: &str = "# Alpha\n\none two three\n\n## Beta\n\nfour five\n";
const BETA_EDIT: &str = r#"[{"target":{"hpath":[{"h":"Alpha"},{"h":"Beta"}]},"edit":{"match":{"old":"four five","new":"four five six"}}}]"#;

struct Sandbox {
    tmp: tempfile::TempDir,
    cache_home: PathBuf,
    home: PathBuf,
}

fn sandbox() -> Sandbox {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache_home = tmp.path().join("xdg-cache");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    Sandbox {
        tmp,
        cache_home,
        home,
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        common::reap_daemon(&self.home, &self.cache_home);
    }
}

impl Sandbox {
    fn workspace(&self) -> PathBuf {
        let ws = self.tmp.path().join("project");
        std::fs::create_dir_all(&ws).expect("mkdir");
        std::fs::write(ws.join("doc.md"), DOC).expect("doc");
        let out = self.run(&ws, &["init"], None, &[]);
        assert!(out.status.success(), "init: {}", stderr(&out));
        ws
    }

    fn run(&self, cwd: &Path, args: &[&str], stdin: Option<&str>, envs: &[(&str, &str)]) -> Output {
        let mut cmd = common::mrd_command(&self.home, &self.cache_home);
        cmd.args(args)
            .current_dir(cwd)
            .env_remove("MERIDIAN_WORKSPACE")
            .env("MERIDIAN_DAEMON_BIN", mrd_bin());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        if let Some(bytes) = stdin {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn mrd");
            common::feed_stdin(&mut child, bytes.as_bytes());
            child.wait_with_output().expect("wait")
        } else {
            cmd.output().expect("spawn mrd")
        }
    }

    fn start_daemon_logged(&self) -> (Child, PathBuf) {
        let log_path = self.tmp.path().join("daemon-stderr.log");
        let log_file = std::fs::File::create(&log_path).expect("create daemon log");
        let mut child = common::mrd_command(&self.home, &self.cache_home)
            .arg("daemon")
            .env_remove("MERIDIAN_WORKSPACE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .expect("spawn daemon");
        let socket = common::child_socket_path(&self.home, &self.cache_home);
        let client = registry::Client::new(socket);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if client.ping().unwrap_or(false) {
                return (child, log_path);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon did not answer a ping");
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn hold_write_lock_for(ws: &Path, hold: Duration) -> std::thread::JoinHandle<()> {
    let ws_for_holder = ws.to_path_buf();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _lock =
            fs::WriteLock::acquire(&fs::WorkspaceRoot(ws_for_holder)).expect("acquire write.lock");
        tx.send(()).expect("signal lock held");
        std::thread::sleep(hold);
    });
    rx.recv().expect("wait for write.lock to be held");
    handle
}

/// Step 1 red / regression gate: an `mrd put` sent while another writer holds
/// `.meridian/write.lock` for 1 s waits out the hold inside its retry budget
/// and commits instead of failing on the first `workspace_busy`, while the
/// engine logs each refused attempt.
#[test]
fn put_retries_past_one_second_write_lock_hold() {
    let sb = sandbox();
    let ws = sb.workspace();
    let (mut daemon, log_path) = sb.start_daemon_logged();

    let warm = sb.run(&ws, &["read", "doc.md"], None, &[]);
    assert!(warm.status.success(), "warm read: {}", stderr(&warm));

    let holder = hold_write_lock_for(&ws, Duration::from_secs(1));
    let started = Instant::now();
    let out = sb.run(&ws, &["put", "doc.md", "--force"], Some(BETA_EDIT), &[]);
    let elapsed = started.elapsed();

    holder.join().expect("holder thread");
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert_eq!(
        out.status.code(),
        Some(0),
        "mrd put must retry past a 1 s write.lock hold (elapsed={elapsed:?}): stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let after = std::fs::read_to_string(ws.join("doc.md")).expect("after");
    assert!(
        after.contains("four five six"),
        "expected edit to land after write.lock release: {after}"
    );

    let daemon_log = std::fs::read_to_string(&log_path).expect("read daemon log");
    assert!(
        daemon_log.contains("registry: refused write splice code=workspace_busy path=doc.md")
            && daemon_log.contains("lock_holder=external"),
        "expected refused-write line in daemon log:\n{daemon_log}"
    );
}

/// When the busy-retry budget runs out, `mrd put` surfaces `workspace_busy`
/// with the engine's words intact and a client wait clause stating how long it
/// waited and over how many attempts on both stderr and `--json`.
#[test]
fn put_refuses_with_wait_summary_when_budget_runs_out() {
    let sb = sandbox();
    let ws = sb.workspace();
    let (mut daemon, _log_path) = sb.start_daemon_logged();

    let warm = sb.run(&ws, &["read", "doc.md"], None, &[]);
    assert!(warm.status.success(), "warm read: {}", stderr(&warm));

    let _lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone())).expect("acquire write.lock");
    let out = sb.run(
        &ws,
        &["put", "doc.md", "--force", "--json"],
        Some(BETA_EDIT),
        &[("MERIDIAN_BUSY_WAIT_MS", "600")],
    );
    drop(_lock);
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert_eq!(
        out.status.code(),
        Some(1),
        "expected refusal exit 1: stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let err_out = stderr(&out);
    assert!(
        err_out.contains("another meridian writer holds .meridian/write.lock")
            && err_out.contains("[client waited ")
            && err_out.contains("against a 600 ms busy-retry budget"),
        "stderr must keep engine words and report wait summary: {err_out}"
    );

    let payload: Value = serde_json::from_str(&stdout(&out)).expect("json error envelope");
    assert_eq!(
        payload["error"]["code"],
        Value::String("workspace_busy".into())
    );
    let json_msg = payload["error"]["message"].as_str().unwrap_or_default();
    assert!(
        json_msg.contains("[client waited ")
            && json_msg.contains("against a 600 ms busy-retry budget"),
        "json error.message must report wait summary: {json_msg}"
    );
}

/// `MERIDIAN_BUSY_WAIT_MS=0` disables retrying for a single-attempt refusal.
#[test]
fn put_with_zero_busy_wait_refuses_immediately() {
    let sb = sandbox();
    let ws = sb.workspace();
    let (mut daemon, _log_path) = sb.start_daemon_logged();

    let warm = sb.run(&ws, &["read", "doc.md"], None, &[]);
    assert!(warm.status.success(), "warm read: {}", stderr(&warm));

    let _lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone())).expect("acquire write.lock");
    let started = Instant::now();
    let out = sb.run(
        &ws,
        &["put", "doc.md", "--force"],
        Some(BETA_EDIT),
        &[("MERIDIAN_BUSY_WAIT_MS", "0")],
    );
    let elapsed = started.elapsed();
    drop(_lock);
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert_eq!(out.status.code(), Some(1));
    let err_out = stderr(&out);
    assert!(
        err_out.contains("another meridian writer holds .meridian/write.lock"),
        "expected workspace_busy: {err_out}"
    );
    assert!(
        !err_out.contains("client waited"),
        "zero budget must not append a wait clause: {err_out}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "zero budget should refuse immediately, took {elapsed:?}"
    );
}

/// A guarded put's premise is re-checked by the engine on every retry: if the
/// target moves while `write.lock` is held, retrying past `workspace_busy`
/// refuses `cas_mismatch` and never lands on the moved bytes.
#[test]
fn guarded_put_refuses_when_premise_moves_during_busy_wait() {
    let sb = sandbox();
    let ws = sb.workspace();
    let (mut daemon, _log_path) = sb.start_daemon_logged();

    let read = sb.run(&ws, &["read", "doc.md", "--json"], None, &[]);
    assert!(read.status.success(), "read: {}", stderr(&read));
    let toc: Value = serde_json::from_str(&stdout(&read)).expect("read json");
    let rows = toc["read"]["toc"].as_array().expect("read.toc array");
    let beta_row = &rows[1];
    let beta_rev = beta_row["sec_rev"]
        .as_str()
        .or_else(|| beta_row["node_rev"].as_str())
        .or_else(|| beta_row["rev"].as_str())
        .unwrap_or_else(|| panic!("Beta rev missing in {beta_row}"))
        .to_owned();

    let ws_for_holder = ws.clone();
    let (tx, rx) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws_for_holder.clone()))
            .expect("acquire write.lock");
        tx.send(()).expect("signal lock held");
        std::thread::sleep(Duration::from_millis(250));
        std::fs::write(
            ws_for_holder.join("doc.md"),
            "# Alpha\n\none two three\n\n## Beta\n\nfour five moved\n",
        )
        .expect("move doc.md under write.lock");
        std::thread::sleep(Duration::from_millis(50));
    });

    rx.recv().expect("wait for write.lock");
    let guarded_edit = format!(
        r#"[{{"target":{{"hpath":[{{"h":"Alpha"}},{{"h":"Beta"}}]}},"edit":{{"match":{{"old":"four five","new":"stale write"}}}},"if_node_rev":"{beta_rev}"}}]"#
    );
    let out = sb.run(&ws, &["put", "doc.md", "--json"], Some(&guarded_edit), &[]);
    holder.join().expect("holder");
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert_eq!(
        out.status.code(),
        Some(1),
        "guarded put on moved premise must refuse: stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let payload: Value = serde_json::from_str(&stdout(&out)).expect("json refusal");
    assert_eq!(
        payload["error"]["code"],
        Value::String("cas_mismatch".into()),
        "expected cas_mismatch after premise moved: {payload}"
    );
    let after = std::fs::read_to_string(ws.join("doc.md")).expect("after");
    assert!(
        after.contains("four five moved") && !after.contains("stale write"),
        "moved content must remain intact: {after}"
    );
}

/// Every other CLI write verb routed through `write_ipc` (`mrd pin`,
/// `mrd pin --retire`, `mrd rm`, `mrd retire mark`) also retries past a busy
/// `write.lock`.
#[test]
fn pin_rm_and_retire_mark_retry_past_busy_lock() {
    let sb = sandbox();
    let ws = sb.workspace();

    // `mrd pin` requires a git work tree to compute the target blob oid.
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws)
        .status()
        .expect("git init");
    assert!(git_init.success(), "git init");

    std::fs::write(ws.join("target.md"), "# Target\n\npinned body\n").expect("target.md");
    std::fs::create_dir_all(ws.join("decisions")).expect("decisions");
    std::fs::write(
        ws.join("decisions/retire.md"),
        "# Retire old\n\n## Holding\n\nOld spelling gone.\n\n\
         ```meridian-retire\n\
         version: 1\n\
         id: old-term\n\
         term: legacy_token\n\
         replacer: modern_token\n\
         control: Usage\n\
         holding:\n\
         \x20 path: decisions/retire.md\n\
         \x20 hpath:\n\
         \x20   - h: Retire old\n\
         \x20   - h: Holding\n\
         route: modern\n\
         proof: put_retries_workspace_busy::pin_rm_and_retire_mark_retry_past_busy_lock — hold write.lock\n\
         ```\n",
    )
    .expect("retire.md");
    std::fs::write(
        ws.join("guide.md"),
        "# Guide\n\n## Usage\n\nUse legacy_token carefully.\n",
    )
    .expect("guide.md");

    let (mut daemon, _log_path) = sb.start_daemon_logged();
    let warm = sb.run(&ws, &["read", "target.md", "--json"], None, &[]);
    assert!(warm.status.success(), "warm target: {}", stderr(&warm));
    let target_toc: Value = serde_json::from_str(&stdout(&warm)).expect("target json");
    let target_rev = target_toc["read"]["file_rev"]
        .as_str()
        .expect("target read.file_rev")
        .to_owned();

    // 1. mrd pin
    let h = hold_write_lock_for(&ws, Duration::from_millis(250));
    let pin = sb.run(&ws, &["pin", "doc.md", "target.md#Target"], None, &[]);
    h.join().expect("holder");
    assert_eq!(
        pin.status.code(),
        Some(0),
        "mrd pin must retry past busy lock: stdout={} stderr={}",
        stdout(&pin),
        stderr(&pin)
    );

    // 2. mrd pin --retire (drops the pin so target.md has no inbound referrers)
    let h = hold_write_lock_for(&ws, Duration::from_millis(250));
    let unpin = sb.run(
        &ws,
        &["pin", "--retire", "doc.md", "target.md#Target"],
        None,
        &[],
    );
    h.join().expect("holder");
    assert_eq!(
        unpin.status.code(),
        Some(0),
        "mrd pin --retire must retry past busy lock: stdout={} stderr={}",
        stdout(&unpin),
        stderr(&unpin)
    );

    // Re-read target.md rev in case pin promoted an anchor into it.
    let reread = sb.run(&ws, &["read", "target.md", "--json"], None, &[]);
    assert!(
        reread.status.success(),
        "reread target: {}",
        stderr(&reread)
    );
    let target_rev_now =
        serde_json::from_str::<Value>(&stdout(&reread)).expect("reread json")["read"]["file_rev"]
            .as_str()
            .unwrap_or(&target_rev)
            .to_owned();

    // 3. mrd rm
    let h = hold_write_lock_for(&ws, Duration::from_millis(250));
    let rm = sb.run(
        &ws,
        &["rm", "target.md", "--rev", &target_rev_now],
        None,
        &[],
    );
    h.join().expect("holder");
    assert_eq!(
        rm.status.code(),
        Some(0),
        "mrd rm must retry past busy lock: stdout={} stderr={}",
        stdout(&rm),
        stderr(&rm)
    );
    assert!(!ws.join("target.md").exists(), "target.md must be removed");

    // 4. mrd retire mark (takes --expect-root from `mrd retire report --json`)
    let report = sb.run(
        &ws,
        &["retire", "report", "--id", "old-term", "--json"],
        None,
        &[],
    );
    assert!(
        report.status.success(),
        "retire report: {}",
        stderr(&report)
    );
    let report_json: Value = serde_json::from_str(&stdout(&report)).expect("retire report json");
    let expect_root = report_json["fingerprint"]
        .as_str()
        .expect("retire report fingerprint")
        .to_owned();

    let h = hold_write_lock_for(&ws, Duration::from_millis(250));
    let mark = sb.run(
        &ws,
        &[
            "retire",
            "mark",
            "--id",
            "old-term",
            "--expect-root",
            &expect_root,
        ],
        None,
        &[],
    );
    h.join().expect("holder");
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert_eq!(
        mark.status.code(),
        Some(0),
        "mrd retire mark must retry past busy lock: stdout={} stderr={}",
        stdout(&mark),
        stderr(&mark)
    );
    let guide_after = std::fs::read_to_string(ws.join("guide.md")).expect("guide after");
    assert!(
        guide_after.contains("retired") || guide_after.contains("decisions/retire.md"),
        "retire mark must have marked guide.md: {guide_after}"
    );
}

/// Regression gate for PR #744 R1 P1: `mrd pin --refresh` on a multi-pin page
/// shares ONE busy-retry budget across the entire refresh (and stops pass 0 on
/// `workspace_busy`) instead of burning `N * budget` across all N rows.
#[test]
fn pin_refresh_shares_one_busy_budget_across_all_rows() {
    let sb = sandbox();
    let ws = sb.workspace();

    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws)
        .status()
        .expect("git init");
    assert!(git_init.success(), "git init");

    let (mut daemon, _log_path) = sb.start_daemon_logged();
    for idx in 0..6 {
        let name = format!("t{idx}.md");
        std::fs::write(ws.join(&name), format!("# T{idx}\n\nbody {idx}\n")).expect("target");
        let pin = sb.run(
            &ws,
            &["pin", "doc.md", &format!("{name}#T{idx}")],
            None,
            &[],
        );
        assert_eq!(pin.status.code(), Some(0), "pin {name}: {}", stderr(&pin));
    }

    let _lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone())).expect("acquire write.lock");
    let started = Instant::now();
    let out = sb.run(
        &ws,
        &["pin", "--refresh", "doc.md"],
        None,
        &[("MERIDIAN_BUSY_WAIT_MS", "300")],
    );
    let elapsed = started.elapsed();
    drop(_lock);
    let _ = daemon.kill();
    let _ = daemon.wait();

    assert_eq!(
        out.status.code(),
        Some(1),
        "expected refresh refusal under held write.lock: stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let err_out = stderr(&out);
    assert!(
        err_out.contains("another meridian writer holds .meridian/write.lock"),
        "expected workspace_busy refusal: {err_out}"
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "6-pin refresh with 300 ms budget must share one budget rather than multiplying N * budget (took {elapsed:?})"
    );
}
