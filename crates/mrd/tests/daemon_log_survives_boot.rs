//! **The daemon's log survives an empty runtime directory (reboot)** (card
//! `engine-log-survives-boot`).
//!
//! On Linux `$XDG_RUNTIME_DIR` (`/run/user/<uid>`) is a tmpfs erased by every
//! reboot. While the Unix socket and pidfile live under `$XDG_RUNTIME_DIR/mrd/`
//! to stay within `sun_path`, a log file has no `sun_path` limit and belongs in
//! the persistent registry directory (`<cache-root>/registry/daemon.log`),
//! beside `state.json` and the `socket` pointer.
//!
//! Three gates:
//!
//! 1. **Auto-spawned daemon survives a wiped runtime directory**: start daemon
//!    1, stop it, wipe and recreate `XDG_RUNTIME_DIR` (simulating a reboot),
//!    start daemon 2, and assert `<cache-root>/registry/daemon.log` holds BOTH
//!    daemons' startup banners with no duplicate lines.
//! 2. **Legacy runtime-stderr spawner is mirrored**: start `mrd daemon` with
//!    stderr pointing at the legacy `<socket-stem>.log` inside `XDG_RUNTIME_DIR`
//!    (the path older supervisors such as `ccc-statusd` open), stop it, wipe
//!    `XDG_RUNTIME_DIR`, and assert `<cache-root>/registry/daemon.log` still
//!    holds the daemon's startup banner.
//! 3. **Custom stderr is untouched**: start `mrd daemon` with stderr pointing
//!    at an arbitrary caller-chosen file (e.g. a test capture) and assert
//!    `<cache-root>/registry/daemon.log` is NOT created.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;

const DOC: &str = "# Alpha\n\nsee [[beta]]\n";
const SETTLE: Duration = Duration::from_secs(15);

struct Sandbox {
    tmp: tempfile::TempDir,
    home: PathBuf,
    cache_home: PathBuf,
    runtime_dir: PathBuf,
    ws: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.reap();
    }
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let cache_home = tmp.path().join("xdg-cache");
        let runtime_dir = tmp.path().join("xdg-runtime");
        let ws = tmp.path().join("project");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&runtime_dir).expect("runtime_dir");
        fs::create_dir_all(ws.join(".git")).expect("git anchor");
        fs::write(ws.join("a.md"), DOC).expect("doc");
        let ws = fs::canonicalize(&ws).expect("canonical ws");
        Self {
            tmp,
            home,
            cache_home,
            runtime_dir,
            ws,
        }
    }

    fn cache_root(&self) -> PathBuf {
        self.cache_home.join("meridian")
    }

    /// The persistent daemon log path under `<cache-root>/registry/daemon.log`.
    fn persistent_log(&self) -> PathBuf {
        common::child_daemon_log(&self.cache_home)
    }

    /// The socket path a child with `XDG_RUNTIME_DIR=self.runtime_dir` derives.
    fn socket_path(&self) -> PathBuf {
        let key = cache::sock_key(&self.cache_root());
        #[cfg(target_os = "linux")]
        {
            self.runtime_dir.join("mrd").join(format!("{key}.sock"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.home
                .join(".cache")
                .join("mrd-run")
                .join(format!("{key}.sock"))
        }
    }

    fn pidfile(&self) -> PathBuf {
        self.socket_path().with_extension("pid")
    }

    fn mrd(&self) -> Command {
        let mut cmd = common::mrd_command(&self.home, &self.cache_home);
        cmd.env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("MRD_TIMING")
            .env_remove("MERIDIAN_WORKSPACE");
        cmd
    }

    fn links_json(&self) -> Value {
        let out = common::retry_while_warming(common::WARMING_BUDGET, || {
            self.mrd()
                .args(["links", "--json"])
                .current_dir(&self.ws)
                .output()
                .expect("mrd links runs")
        });
        assert_eq!(
            out.status.code(),
            Some(0),
            "mrd links failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("links json")
    }

    fn wait_pid(&self) -> i32 {
        let deadline = Instant::now() + SETTLE;
        loop {
            if let Ok(raw) = fs::read_to_string(self.pidfile())
                && let Ok(pid) = raw.trim().parse::<i32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "daemon pidfile {} never appeared",
                self.pidfile().display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn reap(&self) {
        if let Ok(raw) = fs::read_to_string(self.pidfile())
            && let Ok(pid) = raw.trim().parse::<i32>()
            && pid > 0
            && pid != std::process::id().cast_signed()
        {
            // SAFETY: best-effort SIGTERM on our sandbox's daemon during Drop.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    /// Simulate a reboot wiping `$XDG_RUNTIME_DIR` (tmpfs).
    fn wipe_runtime_dir(&self) {
        if self.runtime_dir.exists() {
            fs::remove_dir_all(&self.runtime_dir).expect("remove runtime_dir");
        }
        fs::create_dir_all(&self.runtime_dir).expect("recreate runtime_dir");
    }
}

fn wait_for_text(path: &Path, needle: &str) -> String {
    let deadline = Instant::now() + SETTLE;
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) || Instant::now() >= deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Stop a direct child daemon with SIGTERM and reap it via `wait` (a direct
/// child stays a zombie to `kill(pid, 0)` until `wait` reaps it).
fn stop_child(child: &mut Child) {
    let pid = libc::pid_t::try_from(child.id()).expect("pid fits");
    // SAFETY: SIGTERM to our own live child before reaping it with wait().
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let status = child.wait().expect("wait child daemon");
    assert_eq!(
        status.code(),
        Some(0),
        "daemon should exit cleanly on SIGTERM: {status}"
    );
}

fn hello_over_socket(socket: &Path, ws: &Path) {
    let deadline = Instant::now() + SETTLE;
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(socket) {
            break stream;
        }
        assert!(
            Instant::now() < deadline,
            "daemon never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut line = json!({
        "op": "hello",
        "proto": 1,
        "contract": "v3",
        "workspace": ws.to_str().expect("utf-8 ws"),
    })
    .to_string();
    line.push('\n');
    (&stream).write_all(line.as_bytes()).expect("hello sent");
    let mut response = String::new();
    BufReader::new(&stream)
        .read_line(&mut response)
        .expect("hello answered");
    let ack: Value = serde_json::from_str(&response).expect("hello json");
    assert_eq!(ack["ok"], json!(true), "hello ack: {ack}");
}

#[test]
fn auto_spawned_daemon_log_survives_emptying_runtime_dir() {
    let sb = Sandbox::new();

    // Boot 1: auto-spawn daemon 1, confirm it answered and wrote its startup line.
    let first = sb.links_json();
    assert_eq!(first["source"].as_str(), Some("daemon"), "{first}");
    let pid1 = sb.wait_pid();
    let needle1 = format!("pid {pid1})");
    let before = wait_for_text(&sb.persistent_log(), &needle1);
    assert!(
        before.contains(&needle1),
        "persistent log {} missing boot 1 startup line ({needle1}):\n{before}",
        sb.persistent_log().display()
    );

    // Stop daemon 1 and wipe XDG_RUNTIME_DIR (simulating a reboot on tmpfs).
    common::stop_daemon(pid1);
    sb.wipe_runtime_dir();

    // Boot 2: auto-spawn daemon 2 with an empty runtime directory.
    let second = sb.links_json();
    assert_eq!(second["source"].as_str(), Some("daemon"), "{second}");
    let pid2 = sb.wait_pid();
    assert_ne!(pid1, pid2, "second boot must spawn a fresh daemon");

    let needle2 = format!("pid {pid2})");
    let after = wait_for_text(&sb.persistent_log(), &needle2);
    assert!(
        after.contains(&needle1),
        "boot 1 line ({needle1}) vanished across empty runtime dir:\n{after}"
    );
    assert!(
        after.contains(&needle2),
        "boot 2 line ({needle2}) missing from persistent log:\n{after}"
    );

    // No duplicate mirroring when stderr already IS the persistent log.
    let pid1_banners = after
        .lines()
        .filter(|line| {
            line.starts_with("meridian registry daemon listening on ") && line.contains(&needle1)
        })
        .count();
    assert_eq!(
        pid1_banners, 1,
        "boot 1 banner should appear exactly once, got {pid1_banners}:\n{after}"
    );
}

#[test]
fn legacy_runtime_stderr_spawner_is_mirrored_to_persistent_log() {
    let sb = Sandbox::new();
    let legacy_log = sb.socket_path().with_extension("log");
    fs::create_dir_all(legacy_log.parent().expect("legacy dir")).expect("mkdir legacy");
    let stderr_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&legacy_log)
        .expect("open legacy log");

    let mut child = sb
        .mrd()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn mrd daemon");
    let pid = child.id();

    hello_over_socket(&sb.socket_path(), &sb.ws);

    let needle = format!("pid {pid})");
    let legacy_text = wait_for_text(&legacy_log, &needle);
    assert!(
        legacy_text.contains(&needle),
        "legacy runtime log missing startup line ({needle}):\n{legacy_text}"
    );

    // Stop cleanly and wipe the runtime directory (simulating reboot).
    stop_child(&mut child);
    sb.wipe_runtime_dir();
    assert!(
        !legacy_log.exists(),
        "premise: runtime log was erased by wiping XDG_RUNTIME_DIR"
    );

    let kept = fs::read_to_string(sb.persistent_log()).unwrap_or_default();
    assert!(
        kept.contains("meridian registry daemon listening on ") && kept.contains(&needle),
        "persistent log {} did not retain mirrored startup line ({needle}):\n{kept}",
        sb.persistent_log().display()
    );
}

#[test]
fn custom_stderr_spawner_does_not_mirror_to_persistent_log() {
    let sb = Sandbox::new();
    let custom_err = sb.tmp.path().join("custom.err");
    let stderr_file = File::create(&custom_err).expect("open custom stderr");

    let mut child = sb
        .mrd()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn mrd daemon");
    let pid = child.id();

    hello_over_socket(&sb.socket_path(), &sb.ws);
    let needle = format!("pid {pid})");
    let custom_text = wait_for_text(&custom_err, &needle);
    assert!(
        custom_text.contains(&needle),
        "custom stderr missing startup line:\n{custom_text}"
    );

    stop_child(&mut child);

    assert!(
        !sb.persistent_log().exists(),
        "custom stderr daemon must not create persistent log {}",
        sb.persistent_log().display()
    );
}
