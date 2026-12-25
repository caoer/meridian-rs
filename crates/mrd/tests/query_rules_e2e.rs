//! Query rules in `mrd check` and `mrd arm --remove` (`docs/armed-plane.md`
//! § Part A3), driven through the real binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

mod common;

fn mrd_bin() -> PathBuf {
    std::env::var_os("MRD_BIN")
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_mrd")), PathBuf::from)
}

struct Sandbox {
    #[allow(dead_code)]
    tmp: tempfile::TempDir,
    home: PathBuf,
    cache_home: PathBuf,
    ws: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        common::reap_daemon(&self.home, &self.cache_home);
    }
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let cache_home = tmp.path().join("xdg-cache");
        let ws = tmp.path().join("ws");
        for dir in [&home, &cache_home, &ws] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(
            home.join("MERIDIAN.md"),
            "---\ntype: meridian-config\nversion: 1\n---\n\n# This machine\n",
        )
        .expect("home anchor");
        let s = Sandbox {
            tmp,
            home,
            cache_home,
            ws,
        };
        s.write(
            "MERIDIAN.md",
            "---\ntype: meridian-root\nversion: 1\nname: ws\n---\n\n# The workspace\n",
        );
        s.write("notes/a.md", "---\ntags: [note]\n---\n\n# a\n");
        s.write("other/b.md", "---\ntags: [note]\n---\n\n# b\n");
        s
    }

    fn write(&self, rel: &str, bytes: &str) {
        let path = self.ws.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, bytes).expect("write");
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[])
    }

    fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.run_in(&self.ws, args, env)
    }

    fn run_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut child = common::mrd_command(&self.home, &self.cache_home)
            .args(args)
            .current_dir(cwd)
            .env_remove("MERIDIAN_CONFIG")
            .env_remove("MERIDIAN_WORKSPACE")
            .env("MERIDIAN_DAEMON_BIN", mrd_bin())
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn mrd");
        common::feed_stdin(&mut child, b"");
        child.wait_with_output().expect("wait mrd")
    }

    /// The winner's rev as `mrd rules --json` prints it — what a reviewer reads.
    fn rev(&self, id: &str) -> String {
        let out = self.run(&["rules", ".", "--json"]);
        let json: Value = serde_json::from_slice(&out.stdout).expect("rules --json");
        json["rules"]["rules"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"] == id)
            .and_then(|row| row["chain"][0]["rev"].as_str())
            .unwrap_or_else(|| panic!("{id} not registered: {json}"))
            .to_owned()
    }

    /// Author a rule page at `rules/<id>.md` and arm it in `mode`.
    fn armed(&self, id: &str, tags: &str, extra: &str, body: &str, mode: &str) {
        self.write(
            &format!("rules/{id}.md"),
            &format!("---\ntags: [{tags}]\nid: {id}\n{extra}---\n\n# {id}\n\n{body}"),
        );
        let rev = self.rev(id);
        let out = self.run(&["arm", id, "--mode", mode, "--rev", &rev]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    }

    fn query(&self, id: &str, sql: &str, mode: &str) {
        self.armed(
            id,
            "rules/query",
            "",
            &format!("```sql\n{sql}\n```\n"),
            mode,
        );
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Every page under `notes/` breaks it.
const NOTES: &str = "SELECT path, 'a note' AS detail FROM doc WHERE path LIKE 'notes/%'";

// ── mrd check ─────────────────────────────────────────────────────────────────

#[test]
fn a_block_query_row_fails_the_check_and_a_warn_row_only_prints() {
    let s = Sandbox::new();
    s.query("no-notes", NOTES, "block");
    let out = s.run(&["check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = text(&out);
    assert!(
        said.contains("query `no-notes` (block): 1 row(s)"),
        "{said}"
    );
    assert!(said.contains("notes/a.md — a note"), "{said}");

    let s = Sandbox::new();
    s.query("no-notes", NOTES, "warn");
    let out = s.run(&["check"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("notes/a.md — a note"), "{}", text(&out));
}

#[test]
fn a_control_row_is_never_a_finding_and_its_absence_is_one() {
    let s = Sandbox::new();
    s.armed(
        "no-notes",
        "rules/query",
        "control: notes/a.md\n",
        &format!("```sql\n{NOTES}\n```\n"),
        "block",
    );
    let out = s.run(&["check"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the control alone: {}",
        text(&out)
    );
    assert!(
        text(&out).contains("control notes/a.md fired"),
        "{}",
        text(&out)
    );

    std::fs::remove_file(s.ws.join("notes/a.md")).expect("rm");
    let out = s.run(&["check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("did not report its control `notes/a.md`"),
        "{}",
        text(&out)
    );
}

#[test]
fn a_query_that_cannot_run_or_names_no_path_fails_the_check() {
    for (sql, says) in [
        ("SELECT nothing FROM nowhere", "could not run"),
        ("SELECT path AS page FROM doc", "no `path` column"),
    ] {
        let s = Sandbox::new();
        s.query("broken", sql, "warn");
        let out = s.run(&["check"]);
        assert_eq!(out.status.code(), Some(1), "{sql}: {}", text(&out));
        assert!(text(&out).contains(says), "{sql}: {}", text(&out));
    }
}

#[test]
fn paths_limit_query_rows_but_not_a_rule_that_cannot_run() {
    let s = Sandbox::new();
    s.query("no-notes", NOTES, "block");
    assert_eq!(s.run(&["check", "--", "other"]).status.code(), Some(0));
    assert_eq!(s.run(&["check", "--", "other/b.md"]).status.code(), Some(0));
    assert_eq!(s.run(&["check", "--", "notes"]).status.code(), Some(1));
    let absolute = s.ws.join("notes/a.md");
    assert_eq!(
        s.run(&["check", "--", absolute.to_str().unwrap()])
            .status
            .code(),
        Some(1)
    );

    s.query("broken", "SELECT nothing FROM nowhere", "warn");
    let out = s.run(&["check", "--", "other"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("could not run"), "{}", text(&out));
}

#[test]
fn check_json_carries_each_rule_and_the_armed_rows() {
    let s = Sandbox::new();
    s.armed(
        "no-notes",
        "rules/query",
        "control: notes/a.md\n",
        &format!(
            "```sql\n{}\n```\n",
            NOTES.replace("'notes/%'", "'notes/%' OR path LIKE 'other/%'")
        ),
        "warn",
    );
    let out = s.run(&["check", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
    let rule = &json["rules"][0];
    assert_eq!(rule["id"], "no-notes");
    assert_eq!(rule["page"], "rules/no-notes.md");
    assert_eq!(rule["mode"], "warn");
    assert_eq!(
        rule["rows"],
        serde_json::json!([{ "path": "other/b.md", "detail": "a note" }])
    );
    assert_eq!(
        rule["control"],
        serde_json::json!({ "path": "notes/a.md", "fired": true })
    );
    assert_eq!(rule["error"], Value::Null);
    assert_eq!(json["armed_rows"]["rows"], 1);
    assert_eq!(json["armed_rows"]["red"], serde_json::json!([]));
}

/// `--staged` assesses pins over the index; the queries still read the
/// worktree. A breach only the index carries returns no row, so beside a
/// staged interval the armed line and the JSON name the bytes that were read.
#[test]
fn beside_a_staged_interval_the_armed_plane_names_the_worktree() {
    const ARMED_LINE: &str = "  armed: 1 row(s) in meridian/armed-rules.md";
    let s = Sandbox::new();
    std::fs::remove_file(s.ws.join("notes/a.md")).expect("rm");
    s.query("no-notes", NOTES, "block");

    // The breach is staged and then taken off disk: the index alone has it.
    git(&s.ws, &["init", "-q"]);
    s.write("notes/staged.md", "# staged\n");
    git(&s.ws, &["add", "notes/staged.md"]);
    std::fs::remove_file(s.ws.join("notes/staged.md")).expect("rm");

    let out = s.run(&["check", "--staged"]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("  interval: staged — the bytes a commit would record for notes/staged.md\n"),
        "the staged interval did not print, so this test would pass vacuously: {said}"
    );
    assert!(
        said.contains(&format!(
            "{ARMED_LINE} — queries read the worktree, not the staged bytes\n"
        )),
        "{said}"
    );
    assert!(said.contains("query no-notes (block): 0 row(s)"), "{said}");

    let plain = text(&s.run(&["check"]));
    assert!(
        plain.contains(&format!("{ARMED_LINE}\n")),
        "with no staged interval the armed line carries no interval: {plain}"
    );

    let out = s.run(&["check", "--staged", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
    assert_eq!(json["interval"]["state"], "diverges", "{json}");
    assert_eq!(json["armed_rows"]["interval"], "worktree", "{json}");
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("git runs in the test environment");
    assert!(status.success(), "git {args:?}");
}

#[test]
fn a_drifted_armed_row_is_a_check_finding() {
    let s = Sandbox::new();
    s.query("no-notes", NOTES, "warn");
    s.write(
        "rules/no-notes.md",
        &format!(
            "---\ntags: [rules/query]\nid: no-notes\n---\n\n# edited\n\n```sql\n{NOTES}\n```\n"
        ),
    );
    let out = s.run(&["check"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("edited after arming"), "{}", text(&out));
}

// ── mrd arm --remove ──────────────────────────────────────────────────────────

#[test]
fn remove_deletes_an_off_row_and_refuses_an_armed_absent_or_last_row() {
    let s = Sandbox::new();
    s.query("keep", NOTES, "warn");
    s.query("retire", NOTES, "block");

    let out = s.run(&["arm", "retire", "--remove"]);
    assert_eq!(out.status.code(), Some(1), "an armed row: {}", text(&out));
    assert!(text(&out).contains("--mode off"), "{}", text(&out));

    let rev = s.rev("retire");
    assert!(
        s.run(&["arm", "retire", "--mode", "off", "--rev", &rev])
            .status
            .success()
    );
    std::fs::remove_file(s.ws.join("rules/retire.md")).expect("rm page");
    let out = s.run(&["arm", "retire", "--remove"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let artifact = std::fs::read_to_string(s.ws.join("meridian/armed-rules.md")).unwrap();
    assert!(
        !artifact.contains("retire") && artifact.contains("keep"),
        "{artifact}"
    );
    assert_eq!(s.run(&["rules", "--workspace"]).status.code(), Some(0));

    let out = s.run(&["arm", "retire", "--remove"]);
    assert_eq!(out.status.code(), Some(1), "an absent row: {}", text(&out));

    let rev = s.rev("keep");
    assert!(
        s.run(&["arm", "keep", "--mode", "off", "--rev", &rev])
            .status
            .success()
    );
    let out = s.run(&["arm", "keep", "--remove"]);
    assert_eq!(out.status.code(), Some(1), "the last row: {}", text(&out));
    assert!(text(&out).contains("last row"), "{}", text(&out));

    let out = s.run(&["arm", "keep", "--remove", "--mode", "off"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

/// Daemon-backed `mrd check` (both scoped `-- PATH…` and unscoped) must match
/// the in-process lane byte-for-byte on stdout and exit code across a mix of a
/// passing rule, a failing `block` rule with a `control:`, and a `warn` rule,
/// while proving the warm run used the daemon (no degrade voice) and the cold
/// run used the in-process lane (degrade voice present).
#[test]
fn scoped_check_via_daemon_matches_in_process_verdicts() {
    const DEGRADE_VOICE: &str = "mrd: source: ephemeral";
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.write("source.md", "# Source\n\n## Rule\n\nbody v1\n");
    s.write("rules/controls/notes-control.md", "# control\n");
    s.armed(
        "passing-rule",
        "rules/query",
        "",
        "```sql\nSELECT path, 'never' AS detail FROM doc WHERE path LIKE 'absent/%'\n```\n",
        "block",
    );
    s.armed(
        "no-notes",
        "rules/query",
        "control: rules/controls/notes-control.md\n",
        "```sql\nSELECT path, 'a note' AS detail FROM doc WHERE path LIKE 'notes/%' OR path = 'rules/controls/notes-control.md'\n```\n",
        "block",
    );
    s.armed(
        "warn-other",
        "rules/query",
        "",
        "```sql\nSELECT path, 'advisory' AS detail FROM doc WHERE path LIKE 'other/%'\n```\n",
        "warn",
    );
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);

    let pin = s.run(&["pin", "other/b.md", "source.md#Source/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "pin"]);

    let run_cold = |args: &[&str]| -> Output {
        let mut child = common::mrd_command(&s.home, &s.cache_home)
            .args(args)
            .current_dir(&s.ws)
            .env_remove("MERIDIAN_CONFIG")
            .env_remove("MERIDIAN_WORKSPACE")
            .env("MERIDIAN_DAEMON_BIN", s.tmp.path().join("no-such-daemon"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cold mrd");
        common::feed_stdin(&mut child, b"");
        child.wait_with_output().expect("wait cold mrd")
    };

    let cases: [(&[&str], i32); 6] = [
        (&["check", "--", "other/b.md"], 0),
        (&["check", "--json", "--", "other/b.md"], 0),
        (&["check", "--", "notes/a.md"], 1),
        (&["check", "--json", "--", "notes/a.md"], 1),
        (&["check"], 1),
        (&["check", "--json"], 1),
    ];

    let mut warm_outputs = Vec::new();
    for (args, expected_code) in cases {
        let warm = s.run(args);
        let warm_err = String::from_utf8_lossy(&warm.stderr);
        assert_eq!(
            warm.status.code(),
            Some(expected_code),
            "warm {args:?}: {}",
            text(&warm)
        );
        assert!(
            !warm_err.contains(DEGRADE_VOICE),
            "warm {args:?} must ride the daemon without degrading: {warm_err}"
        );
        warm_outputs.push(warm);
    }

    // Reap the daemon so the cold runs take the in-process lane.
    common::reap_daemon(&s.home, &s.cache_home);
    for ((args, expected_code), warm) in cases.iter().zip(warm_outputs) {
        let cold = run_cold(args);
        let cold_err = String::from_utf8_lossy(&cold.stderr);
        assert_eq!(
            cold.status.code(),
            Some(*expected_code),
            "cold {args:?}: {}",
            text(&cold)
        );
        assert!(
            cold_err.contains(DEGRADE_VOICE),
            "cold {args:?} must degrade to the in-process lane: {cold_err}"
        );
        assert_eq!(
            String::from_utf8_lossy(&warm.stdout),
            String::from_utf8_lossy(&cold.stdout),
            "{args:?}: daemon and in-process lanes must print one answer"
        );
    }
}

/// Scoped `mrd check -- PATH` riding the daemon must reflect an edit written
/// right before the check (entry-current § A.11, never a stale snapshot).
#[test]
fn scoped_check_via_daemon_catches_immediate_breach_after_clean_run() {
    let s = Sandbox::new();
    std::fs::remove_file(s.ws.join("notes/a.md")).expect("rm");
    s.query("no-notes", NOTES, "block");
    // Spawn the daemon and register `s.ws`, matching a desk's already-held
    // workspace.
    let warm = s.run(&["links", "MERIDIAN.md"]);
    assert_eq!(warm.status.code(), Some(0), "warm: {}", text(&warm));

    let clean = s.run(&["check", "--", "notes/fresh.md"]);
    assert_eq!(clean.status.code(), Some(0), "clean: {}", text(&clean));

    s.write("notes/fresh.md", "# fresh breach\n");
    let red = s.run(&["check", "--", "notes/fresh.md"]);
    let said = text(&red);
    assert_eq!(red.status.code(), Some(1), "breach must fail: {said}");
    assert!(said.contains("notes/fresh.md — a note"), "{said}");
    assert!(
        !String::from_utf8_lossy(&red.stderr).contains("mrd: source: ephemeral"),
        "must serve through the daemon: {said}"
    );
}

/// P1 #1: `mrd check` in an unregistered git worktree must NOT register that
/// worktree in the shared resident daemon — the daemon's workspace list stays
/// unchanged before and after the check.
#[test]
fn unregistered_worktree_check_leaves_daemon_workspace_list_unchanged() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.query("no-notes", NOTES, "block");
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);

    // Spawn and prime the shared daemon on the main checkout `s.ws`.
    let warm = s.run(&["links", "MERIDIAN.md"]);
    assert_eq!(warm.status.code(), Some(0), "warm: {}", text(&warm));

    // Create a git worktree outside `s.ws`, unregistered in the daemon.
    let wt = s.tmp.path().join("wt-worktree");
    git(
        &s.ws,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            wt.to_str().expect("utf8"),
            "HEAD",
        ],
    );

    let client = registry::Client::new(common::child_socket_path(&s.home, &s.cache_home));
    let before: Vec<PathBuf> = client
        .list()
        .expect("list before")
        .into_iter()
        .map(|e| e.workspace)
        .collect();
    let ws_canon = std::fs::canonicalize(&s.ws).expect("canon ws");
    assert_eq!(before, vec![ws_canon], "main checkout is held by daemon");

    let run_in_wt = |args: &[&str]| -> Output {
        let mut child = common::mrd_command(&s.home, &s.cache_home)
            .args(args)
            .current_dir(&wt)
            .env_remove("MERIDIAN_CONFIG")
            .env_remove("MERIDIAN_WORKSPACE")
            .env("MERIDIAN_DAEMON_BIN", mrd_bin())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn mrd in worktree");
        common::feed_stdin(&mut child, b"");
        child.wait_with_output().expect("wait mrd in worktree")
    };

    let clean = run_in_wt(&["check", "--", "other/b.md"]);
    assert_eq!(clean.status.code(), Some(0), "wt clean: {}", text(&clean));

    let breach = run_in_wt(&["check", "--", "notes/a.md"]);
    assert_eq!(
        breach.status.code(),
        Some(1),
        "wt breach: {}",
        text(&breach)
    );

    let after: Vec<PathBuf> = client
        .list()
        .expect("list after")
        .into_iter()
        .map(|e| e.workspace)
        .collect();
    assert_eq!(
        before, after,
        "worktree check must leave daemon workspace list unchanged"
    );
}

/// Every face relation whole: a row the overlay gets wrong anywhere differs.
const EVERY_ROW: &str = "SELECT path, detail FROM (
    SELECT path, 'doc ' || t::VARCHAR AS detail FROM doc t
    UNION ALL SELECT path, 'frontmatter ' || t::VARCHAR FROM frontmatter t
    UNION ALL SELECT path, 'section ' || t::VARCHAR FROM section t
    UNION ALL SELECT src_path, 'link ' || t::VARCHAR FROM link t
    UNION ALL SELECT src_path, 'frontmatter_link ' || t::VARCHAR FROM frontmatter_link t
    UNION ALL SELECT src_path, 'lock ' || t::VARCHAR FROM lock t
    UNION ALL SELECT path, 'tag_all ' || t::VARCHAR FROM tag_all t
    UNION ALL SELECT path, 'frontmatter_fault ' || t::VARCHAR FROM frontmatter_fault t
    UNION ALL SELECT path, 'task ' || t::VARCHAR FROM task t
    UNION ALL SELECT path, 'body ' || t::VARCHAR FROM main.body t
    UNION ALL SELECT path, 'base ' || t::VARCHAR FROM base t
    UNION ALL SELECT path, 'base_view ' || t::VARCHAR FROM base_view t
    UNION ALL SELECT path, 'base_formula ' || t::VARCHAR FROM base_formula t
    UNION ALL SELECT path, 'backlink ' || t::VARCHAR FROM backlink t
    UNION ALL SELECT src_path, 'dangling ' || t::VARCHAR FROM dangling t
    UNION ALL SELECT path, 'record ' || t::VARCHAR FROM record t
    UNION ALL SELECT 'notes/stamp', as_of_fingerprint || ' ' || base_fold FROM _meridian_view
) ORDER BY ALL";

/// A repository with two query rules armed and a worktree of it whose pages,
/// names, pins and `.base` files differ in every way a branch can.
fn checkout_and_worktree() -> (Sandbox, PathBuf) {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.write(".gitignore", "*.csv\n");
    s.write(
        "notes/hub.md",
        "---\nup: \"[[moved]]\"\n---\n\n# Hub\n\n[[b]] [[gone]] [[moved]] [[Old Name]] [[New Name]] \
         [[born]] [[bases/one.base]] [[bases/two.base]] [[bases/three.base]] [[data.csv]] #hub\n\n\
         - [ ] a task\n",
    );
    s.write("notes/data.csv", "in the main checkout alone\n");
    s.write(
        "notes/named.md",
        "---\naliases: [Old Name]\n---\n\n# named\n",
    );
    s.write("notes/gone.md", "# gone\n");
    s.write("notes/moved.md", "# moved\n\n## Rule\n\nbody\n");
    s.write("notes/keeper.md", "# keeper\n");
    s.write(
        "bases/one.base",
        "views:\n  - type: table\n    name: first\n",
    );
    s.write("bases/two.base", "formulas:\n  x: 1 + 1\n");
    s.query("every-row", EVERY_ROW, "block");
    s.query("cannot-run", "SELECT path FROM no_such_relation", "warn");
    let pin = s.run(&["pin", "notes/keeper.md", "notes/moved.md#moved/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);

    let wt = s.tmp.path().join("wt");
    let wt_arg = wt.to_str().expect("utf8");
    git(
        &s.ws,
        &["worktree", "add", "--quiet", "--detach", wt_arg, "HEAD"],
    );
    let write = |rel: &str, body: &str| std::fs::write(wt.join(rel), body).expect("write");
    write("notes/born.md", "# born\n\n[[hub]] [[nowhere]]\n");
    write(
        "notes/named.md",
        "---\naliases: [New Name]\n---\n\n# named\n",
    );
    write("other/named.md", "---\nbroken: [\n---\n\n# another named\n");
    std::fs::copy(wt.join("other/b.md"), wt.join("notes/b.md")).expect("copy");
    std::fs::remove_file(wt.join("notes/gone.md")).expect("rm");
    std::fs::rename(wt.join("notes/moved.md"), wt.join("other/moved.md")).expect("mv");
    write(
        "bases/one.base",
        "views:\n  - type: cards\n    name: second\n",
    );
    std::fs::remove_file(wt.join("bases/two.base")).expect("rm");
    write("bases/three.base", "views: 7\n");
    (s, wt)
}

/// The `every-row` rule's rows in a `check --json` answer.
fn every_row(answer: &Value) -> Vec<String> {
    let rules = answer["rules"].as_array().expect("rules");
    let rule = rules
        .iter()
        .find(|rule| rule["id"] == "every-row")
        .expect("every-row");
    rule["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(Value::to_string)
        .collect()
}

/// The rules of a `check --json` answer.
/// `DuckDB`'s "Did you mean" hint names whatever tables a lane holds, so an
/// error is compared by its first line.
fn verdicts(answer: &Value) -> Value {
    let mut rules = answer["rules"].clone();
    for rule in rules.as_array_mut().expect("rules") {
        let error = rule["error"]
            .as_str()
            .and_then(|error| error.lines().next());
        if let Some(error) = error.map(str::to_owned) {
            rule["error"] = Value::String(error);
        }
    }
    rules
}

/// `mrd check --json -- PATHS` in the worktree `wt` of `s`.
fn worktree_check(s: &Sandbox, wt: &Path, paths: &[&str], daemon_bin: PathBuf) -> Output {
    common::mrd_command(&s.home, &s.cache_home)
        .args(["check", "--json", "--"])
        .args(paths)
        .current_dir(wt)
        .env_remove("MERIDIAN_CONFIG")
        .env_remove("MERIDIAN_WORKSPACE")
        .env("MERIDIAN_DAEMON_BIN", daemon_bin)
        .env("MRD_TIMING", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run mrd in the worktree")
}

/// `mrd check -- PATH…` in a git worktree the daemon does not hold is answered
/// through the daemon's held checkout (`docs/wire-contract.md` § A.11.1) with
/// exactly the rows of the in-process build, and the daemon holds nothing more
/// than before.
#[test]
fn a_worktree_check_over_the_held_checkout_answers_as_the_in_process_build() {
    let (s, wt) = checkout_and_worktree();
    let check = |daemon_bin| worktree_check(&s, &wt, &["notes", "other", "bases"], daemon_bin);
    let workspaces = || -> Vec<PathBuf> {
        registry::Client::new(common::child_socket_path(&s.home, &s.cache_home))
            .list()
            .expect("list")
            .into_iter()
            .map(|entry| entry.workspace)
            .collect()
    };
    let warm = s.run(&["links", "MERIDIAN.md"]);
    assert_eq!(warm.status.code(), Some(0), "warm: {}", text(&warm));
    let before = workspaces();

    let served = check(mrd_bin());
    let lane = "check.armed.daemon_sql_worktree";
    assert!(text(&served).contains(lane), "{}", text(&served));
    assert_eq!(workspaces(), before, "the worktree registers nothing");
    // The main checkout still answers for itself after the overlay.
    let main = s.run(&["check", "--json", "--", "notes"]);
    let main = String::from_utf8_lossy(&main.stdout).into_owned();
    assert!(
        main.contains("notes/gone.md") && !main.contains("notes/born.md"),
        "{main}"
    );

    common::reap_daemon(&s.home, &s.cache_home);
    let built = check(s.tmp.path().join("no-such-daemon"));
    assert!(!text(&built).contains(lane), "{}", text(&built));
    assert_eq!(served.status.code(), Some(1), "{}", text(&served));
    assert_eq!(built.status.code(), served.status.code());
    let (served, built): (Value, Value) = (
        serde_json::from_slice(&served.stdout).expect("json"),
        serde_json::from_slice(&built.stdout).expect("json"),
    );
    let (served_rows, built_rows) = (every_row(&served), every_row(&built));
    assert!(built_rows.len() > 60, "{built_rows:#?}");
    let odd: Vec<_> = served_rows
        .iter()
        .filter(|row| !built_rows.contains(row))
        .collect();
    assert!(
        odd.is_empty(),
        "rows only the daemon's answer has: {odd:#?}"
    );
    assert_eq!(served_rows, built_rows);
    assert_eq!(verdicts(&served), verdicts(&built));
}

/// The stderr line of a worktree check the held checkout did not answer.
const BUILT_HERE: &str = "its corpus is built in this process";

/// A page of the held checkout that cannot be read is that checkout's fault: the
/// worktree's check says so in one line and answers from its own files.
#[cfg(unix)]
#[test]
fn a_fault_of_the_held_checkout_does_not_fail_a_worktree_check() {
    use std::os::unix::fs::PermissionsExt as _;
    let (s, wt) = checkout_and_worktree();
    let warm = s.run(&["links", "MERIDIAN.md"]);
    assert_eq!(warm.status.code(), Some(0), "warm: {}", text(&warm));
    s.write("notes/locked.md", "# locked\n");
    let locked = s.ws.join("notes/locked.md");
    let mode = |bits| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(bits));
    mode(0o000).expect("chmod 000");
    let served = worktree_check(&s, &wt, &["notes", "other"], mrd_bin());
    mode(0o644).expect("chmod 644");
    common::reap_daemon(&s.home, &s.cache_home);
    let built = worktree_check(&s, &wt, &["notes", "other"], s.tmp.path().join("none"));

    let stderr = String::from_utf8_lossy(&served.stderr).into_owned();
    assert_eq!(stderr.matches(BUILT_HERE).count(), 1, "{stderr}");
    assert_eq!(served.status.code(), built.status.code(), "{stderr}");
    let json = |out: &Output| serde_json::from_slice::<Value>(&out.stdout).expect("json");
    assert_eq!(verdicts(&json(&served)), verdicts(&json(&built)));
}

/// Two pages of the held checkout link one ignored file, one projected before
/// the file came and one after, so their stored `exclusion` differs. The
/// worktree has the file, and both of its rows say so.
#[test]
fn a_worktree_check_corrects_every_stored_exclusion_of_a_target() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.write(".gitignore", "*.csv\n");
    s.write("notes/first.md", "# first\n\n[[data.csv]]\n");
    s.query(
        "exclusions",
        "SELECT src_path AS path, coalesce(exclusion, 'none') AS detail FROM link \
         WHERE target_raw = 'data.csv' ORDER BY ALL",
        "block",
    );
    let project = || {
        let out = s.run(&["sql", "SELECT count(*) FROM link"]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    };
    project();
    s.write("notes/data.csv", "ignored\n");
    s.write("notes/second.md", "# second\n\n[[data.csv]]\n");
    project();
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);
    let wt = s.tmp.path().join("wt");
    let wt_arg = wt.to_str().expect("utf8");
    git(
        &s.ws,
        &["worktree", "add", "--quiet", "--detach", wt_arg, "HEAD"],
    );
    std::fs::write(wt.join("notes/data.csv"), "ignored\n").expect("write");

    let served = worktree_check(&s, &wt, &["notes"], mrd_bin());
    common::reap_daemon(&s.home, &s.cache_home);
    let built = worktree_check(&s, &wt, &["notes"], s.tmp.path().join("none"));
    assert!(!text(&served).contains(BUILT_HERE), "{}", text(&served));
    let json = |out: &Output| serde_json::from_slice::<Value>(&out.stdout).expect("json");
    let (served, built) = (json(&served), json(&built));
    assert!(!built.to_string().contains("none"), "{built}");
    assert_eq!(verdicts(&served), verdicts(&built));
}

/// Proxy a running daemon's Unix socket, letting `intercept` answer any frame
/// directly (`Some(reply)`) or forward it upstream (`None`). Returns the path
/// of the moved real socket so the caller restores it before teardown.
#[cfg(unix)]
fn start_socket_proxy(
    socket: &Path,
    intercept: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
) -> PathBuf {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;

    let real = socket.with_extension("real");
    std::fs::rename(socket, &real).expect("move daemon socket");
    let listener = UnixListener::bind(socket).expect("bind proxy socket");
    let intercept = Arc::new(intercept);
    let upstream = real.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (intercept, upstream) = (Arc::clone(&intercept), upstream.clone());
            std::thread::spawn(move || {
                let Ok(mut to) = UnixStream::connect(&upstream) else {
                    return;
                };
                let Ok(from_stream) = to.try_clone() else {
                    return;
                };
                let Ok(mut back) = client.try_clone() else {
                    return;
                };
                let mut from = BufReader::new(from_stream);
                for line in BufReader::new(client).lines().map_while(Result::ok) {
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                        break;
                    };
                    if let Some(reply) = intercept(&frame) {
                        if writeln!(back, "{reply}").is_err() {
                            break;
                        }
                        continue;
                    }
                    if writeln!(to, "{line}").is_err() {
                        break;
                    }
                    let mut answer = String::new();
                    if from.read_line(&mut answer).is_err() || answer.is_empty() {
                        break;
                    }
                    if back.write_all(answer.as_bytes()).is_err() {
                        break;
                    }
                }
            });
        }
    });
    real
}

/// A retry-class refusal (`corpus_warming`) from the held checkout's
/// `sql_worktree` door must be waited out and retried rather than falling back
/// immediately to an in-process whole-corpus build.
#[cfg(unix)]
#[test]
fn a_warming_held_checkout_is_asked_again_and_no_corpus_is_built_here() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (s, wt) = checkout_and_worktree();
    let warm = s.run(&["sql", "SELECT 1"]);
    assert_eq!(warm.status.code(), Some(0), "{}", text(&warm));
    let socket = common::child_socket_path(&s.home, &s.cache_home);
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    let real = start_socket_proxy(&socket, move |frame| {
        if frame["op"] == "sql_worktree" && seen.fetch_add(1, Ordering::SeqCst) == 0 {
            Some(serde_json::json!({
                "id": frame["id"],
                "ok": false,
                "error": {
                    "code": "corpus_warming",
                    "recovery": "retry",
                    "message": "warming"
                }
            }))
        } else {
            None
        }
    });

    let out = worktree_check(&s, &wt, &["notes"], mrd_bin());
    let _ = std::fs::remove_file(&socket);
    std::fs::rename(&real, &socket).expect("restore daemon socket");
    assert!(!text(&out).contains(BUILT_HERE), "{}", text(&out));
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// A persistent busy refusal (`workspace_busy`, which happens after the daemon
/// already read the worktree) retries only a few times (3 attempts total) and
/// then falls back to the in-process build with one stderr line.
#[cfg(unix)]
#[test]
fn a_busy_held_checkout_retries_a_few_times_then_falls_back() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (s, wt) = checkout_and_worktree();
    let warm = s.run(&["sql", "SELECT 1"]);
    assert_eq!(warm.status.code(), Some(0), "{}", text(&warm));
    let socket = common::child_socket_path(&s.home, &s.cache_home);
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    let real = start_socket_proxy(&socket, move |frame| {
        if frame["op"] == "sql_worktree" {
            seen.fetch_add(1, Ordering::SeqCst);
            Some(serde_json::json!({
                "id": frame["id"],
                "ok": false,
                "error": {
                    "code": "workspace_busy",
                    "recovery": "retry",
                    "message": "busy"
                }
            }))
        } else {
            None
        }
    });

    let out = worktree_check(&s, &wt, &["notes"], mrd_bin());
    let _ = std::fs::remove_file(&socket);
    std::fs::rename(&real, &socket).expect("restore daemon socket");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(asked.load(Ordering::SeqCst), 3, "{stderr}");
    assert_eq!(stderr.matches(BUILT_HERE).count(), 1, "{stderr}");
}

/// A held-store memory refusal (`Out of Memory`) in a `sql_worktree` answer
/// falls back to the in-process build rather than reporting a false finding on
/// the worktree; and a refused `hello` on the held checkout voices why it fell
/// back instead of staying silent.
#[cfg(unix)]
#[test]
fn a_store_memory_refusal_and_refused_hello_voice_fallback_without_false_findings() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (s, wt) = checkout_and_worktree();
    let warm = s.run(&["sql", "SELECT 1"]);
    assert_eq!(warm.status.code(), Some(0), "{}", text(&warm));
    let socket = common::child_socket_path(&s.home, &s.cache_home);
    let refuse_hello = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&refuse_hello);
    let real = start_socket_proxy(&socket, move |frame| {
        if frame["op"] == "hello" && flag.load(Ordering::SeqCst) {
            return Some(serde_json::json!({
                "id": frame["id"],
                "ok": false,
                "error": {
                    "code": "bad_request",
                    "recovery": "fix",
                    "message": "hello rejected for test"
                }
            }));
        }
        if frame["op"] == "sql_worktree" {
            let count = frame["queries"].as_array().map_or(1, Vec::len);
            let answers: Vec<Value> = (0..count)
                .map(|_| {
                    serde_json::json!({
                        "columns": [],
                        "rows": [],
                        "row_count": 0,
                        "error": "Out of Memory Error: failed to allocate data of size 4.0 MiB (26.9 MiB/27.0 MiB used)"
                    })
                })
                .collect();
            return Some(serde_json::json!({
                "id": frame["id"],
                "ok": true,
                "body": {
                    "worktree_fingerprint": "b3b:test",
                    "differing": 1,
                    "answers": answers
                }
            }));
        }
        None
    });

    let oom = worktree_check(&s, &wt, &["notes"], mrd_bin());
    refuse_hello.store(true, Ordering::SeqCst);
    let refused = worktree_check(&s, &wt, &["notes"], mrd_bin());
    let _ = std::fs::remove_file(&socket);
    std::fs::rename(&real, &socket).expect("restore daemon socket");
    common::reap_daemon(&s.home, &s.cache_home);
    let built = worktree_check(&s, &wt, &["notes"], s.tmp.path().join("none"));

    let oom_err = String::from_utf8_lossy(&oom.stderr);
    assert_eq!(oom_err.matches(BUILT_HERE).count(), 1, "{oom_err}");
    assert!(oom_err.contains("ran out of memory"), "{oom_err}");
    let json = |out: &Output| serde_json::from_slice::<Value>(&out.stdout).expect("json");
    assert_eq!(verdicts(&json(&oom)), verdicts(&json(&built)));

    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused_err.matches(BUILT_HERE).count(), 1, "{refused_err}");
    assert!(
        refused_err.contains("daemon refused hello"),
        "{refused_err}"
    );
    assert_eq!(verdicts(&json(&refused)), verdicts(&json(&built)));
}

/// P1 #2: `chmod 000` on a named page with a red pin must refuse with exit 2
/// (not silently skip and exit 0), both with and without `--commit-gate`.
#[cfg(unix)]
#[test]
fn unreadable_named_page_refuses_exit_2_with_and_without_commit_gate() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.write("source.md", "# Source\n\n## Rule\n\nv1\n");
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);

    let pin = s.run(&["pin", "notes/a.md", "source.md#Source/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    // Drift the pinned section so `notes/a.md` carries a real red pin.
    s.write("source.md", "# Source\n\n## Rule\n\nDRIFTED\n");
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "drift"]);

    let locked = s.ws.join("notes/a.md");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let plain = s.run(&["check", "--", "notes/a.md"]);
    let gate = s.run(&["check", "--commit-gate", "--", "notes/a.md"]);

    // Restore permissions before assertions so tempdir cleanup always succeeds.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");

    assert_eq!(
        plain.status.code(),
        Some(2),
        "unreadable named page must refuse exit 2: {}",
        text(&plain)
    );
    assert_eq!(
        gate.status.code(),
        Some(2),
        "unreadable named page under --commit-gate must refuse exit 2: {}",
        text(&gate)
    );
}

/// P1 #3: `mrd check -- DIR` (with and without `--commit-gate`) must descend
/// into a nested git checkout under `DIR` and catch a red pin inside it,
/// matching the whole-corpus check.
#[test]
fn scoped_check_walks_nested_git_checkout_matching_whole_check() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    git(&s.ws, &["config", "user.email", "test@example.invalid"]);
    git(&s.ws, &["config", "user.name", "test"]);
    s.write("source.md", "# Source\n\n## Rule\n\nv1\n");
    s.write("sub/nested/card.md", "# Nested\n\nbody\n");
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "seed"]);

    let pin = s.run(&["pin", "sub/nested/card.md", "source.md#Source/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    s.write("source.md", "# Source\n\n## Rule\n\nDRIFTED\n");
    git(&s.ws, &["add", "-A"]);
    git(&s.ws, &["commit", "-q", "-m", "drift"]);

    // Turn `sub/nested` into a nested git checkout.
    git(&s.ws.join("sub/nested"), &["init", "-q"]);

    let whole = s.run(&["check"]);
    let scoped = s.run(&["check", "--", "sub"]);
    let scoped_gate = s.run(&["check", "--commit-gate", "--", "sub"]);

    assert_eq!(whole.status.code(), Some(1), "whole: {}", text(&whole));
    assert_eq!(
        scoped.status.code(),
        Some(1),
        "scoped check -- sub must catch red pin in nested git checkout: {}",
        text(&scoped)
    );
    assert!(
        text(&scoped).contains("sub/nested/card.md"),
        "scoped check must name sub/nested/card.md: {}",
        text(&scoped)
    );
    assert_eq!(
        scoped_gate.status.code(),
        Some(1),
        "scoped --commit-gate -- sub must catch red pin in nested git checkout: {}",
        text(&scoped_gate)
    );
}

/// Commit `repo` as it stands.
fn commit_all(repo: &Path, message: &str) {
    git(repo, &["config", "user.email", "test@example.invalid"]);
    git(repo, &["config", "user.name", "test"]);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", message]);
}

/// The corpus walk leaves symlinks out, so a pin whose target is now reached
/// through one is red in the whole check; the scoped lanes say the same, for a
/// linked page, a linked directory and a page of a mounted root.
#[cfg(unix)]
#[test]
fn scoped_check_refuses_a_target_behind_a_symlink_like_the_whole_check() {
    for (target, linked) in [
        ("source.md", "source.md"),
        ("spec/source.md", "spec"),
        ("ext:spec/source.md", "spec"),
    ] {
        let s = Sandbox::new();
        let ext = s.tmp.path().join("ext");
        std::fs::create_dir_all(ext.join("spec")).expect("ext");
        std::fs::write(
            ext.join("MERIDIAN.md"),
            "---\ntype: meridian-root\nversion: 1\nname: ext\n---\n\n# Ext\n",
        )
        .expect("ext anchor");
        std::fs::write(
            s.home.join("MERIDIAN.md"),
            format!(
                "---\ntype: meridian-config\nversion: 1\n---\n# mounts\n\n```meridian-mount\n\
                 name: ext\npath: {}\n```\n",
                ext.display()
            ),
        )
        .expect("home anchor");
        git(&s.ws, &["init", "-q"]);
        let (root, rel) = match target.split_once(':') {
            Some((_, rel)) => (&ext, rel),
            None => (&s.ws, target),
        };
        let page = root.join(rel);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("mkdir");
        std::fs::write(&page, "# Source\n\n## Rule\n\nv1\n").expect("source");
        git(&ext, &["init", "-q"]);
        commit_all(&ext, "seed");
        commit_all(&s.ws, "seed");

        let pin = s.run(&["pin", "notes/a.md", &format!("{target}#Source/Rule")]);
        assert_eq!(pin.status.code(), Some(0), "pin {target}: {}", text(&pin));
        commit_all(&s.ws, "pin");
        let green = s.run(&["check", "--commit-gate", "--", "notes/a.md"]);
        assert_eq!(green.status.code(), Some(0), "{target}: {}", text(&green));

        std::fs::rename(root.join(linked), root.join("moved")).expect("move");
        std::os::unix::fs::symlink("moved", root.join(linked)).expect("symlink");
        commit_all(root, "link");

        for args in [
            &["check"][..],
            &["check", "--", "notes/a.md"],
            &["check", "--commit-gate", "--", "notes/a.md"],
        ] {
            let out = s.run(args);
            assert_eq!(
                out.status.code(),
                Some(1),
                "{target} {args:?}: {}",
                text(&out)
            );
        }
    }
}

/// A commit that replaces a directory with a file names the pages it deleted;
/// their parent is no longer a directory, and they are absent, not unreadable.
#[test]
fn scoped_check_passes_a_deleted_page_whose_directory_became_a_file() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    commit_all(&s.ws, "seed");
    std::fs::remove_dir_all(s.ws.join("notes")).expect("rm notes");
    s.write("notes", "now a file\n");
    git(&s.ws, &["add", "-A"]);

    for args in [
        &["check", "--", "notes/a.md"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out));
    }
}

/// The whole check skips what it cannot read outside the hash domain; naming
/// that page or directory does not refuse either.
#[cfg(unix)]
#[test]
fn scoped_check_skips_unreadable_paths_outside_the_hash_domain() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write(
        "meridian/domain.md",
        "---\nversion: 1\nignore:\n  - \"ignored/**\"\n---\n",
    );
    s.write("ignored/page.md", "# Page\n");
    commit_all(&s.ws, "seed");
    s.write("ignored/dir/page.md", "# Page\n");
    s.write(".private/page.md", "# Page\n");

    let locked = ["ignored/page.md", "ignored/dir", ".private"];
    let chmod = |mode_of: fn(bool) -> u32| {
        for rel in locked {
            let path = s.ws.join(rel);
            let mode = mode_of(path.is_dir());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        }
    };
    chmod(|_| 0o000);
    let whole = s.run(&["check"]);
    let mut scoped = Vec::new();
    for rel in locked.into_iter().chain([".private/page.md"]) {
        scoped.push((rel, s.run(&["check", "--", rel])));
        scoped.push((rel, s.run(&["check", "--commit-gate", "--", rel])));
    }
    // Restore permissions before assertions so tempdir cleanup always succeeds.
    chmod(|is_dir| if is_dir { 0o755 } else { 0o644 });

    assert_eq!(whole.status.code(), Some(0), "whole: {}", text(&whole));
    for (rel, out) in scoped {
        assert_eq!(out.status.code(), Some(0), "{rel}: {}", text(&out));
    }
}

/// Where a pin's target moved, changed name or changed bytes, the scoped check
/// resolves the spelling as the whole check does: over the pages on disk and in
/// the index, tracked or not, by path and by alias. The names come from the
/// daemon that holds the workspace, then, with no daemon, from the disk.
#[test]
#[allow(clippy::too_many_lines)] // one table of cases, each a whole change
fn scoped_check_resolves_a_target_like_the_whole_check() {
    // The case, what happens after the pin is committed, the paths named, and
    // the exit of the plain check and of the commit gate.
    type Case<'a> = (&'a str, &'a dyn Fn(&Sandbox), &'a [&'a str], i32, i32);
    const TARGET: &str = "# Target\n\n## Rule\n\nv1\n";
    let rename = |s: &Sandbox, to: &str| {
        let to = s.ws.join(to);
        std::fs::create_dir_all(to.parent().expect("parent")).expect("mkdir");
        std::fs::rename(s.ws.join("zz-target.md"), to).expect("rename");
    };
    let respell = |s: &Sandbox, spelling: &str| {
        let page = std::fs::read_to_string(s.ws.join("notes/a.md")).expect("holder");
        let respelled = page.replace("zz-target", spelling);
        assert_ne!(page, respelled, "the lock names zz-target");
        s.write("notes/a.md", &respelled);
    };
    let cases: &[Case<'_>] = &[
        (
            "moved in the index",
            &|s| {
                rename(s, "docs/zz-target.md");
                git(&s.ws, &["add", "-A"]);
            },
            &["notes/a.md"],
            0,
            0,
        ),
        (
            "moved on disk only",
            &|s| rename(s, "docs/zz-target.md"),
            &["notes/a.md"],
            0,
            0, // unstaged rename leaves clean zz-target.md intact in the git index
        ),
        (
            "moved on disk and drifted",
            &|s| {
                rename(s, "docs/zz-target.md");
                s.write("docs/zz-target.md", "# Target\n\n## Rule\n\nv2\n");
            },
            &["notes/a.md"],
            1,
            0, // worktree drifts, while the git index still holds clean zz-target.md
        ),
        (
            "an untracked page named by its path tail",
            &|s| {
                respell(s, "nested/zz-target");
                commit_all(&s.ws, "respell");
                rename(s, "deep/nested/zz-target.md");
            },
            &["notes/a.md"],
            0,
            1, // worktree resolves the untracked tail; commit-gate refuses since it is absent from the index
        ),
        (
            "an alias with a slash",
            &|s| {
                respell(s, "team/short");
                s.write(
                    "zz-target.md",
                    &format!("---\naliases: [team/short]\n---\n{TARGET}"),
                );
                commit_all(&s.ws, "alias");
            },
            &["notes/a.md"],
            0,
            0,
        ),
        (
            "a page staged as non-UTF-8 beside a good worktree copy",
            &|s| {
                std::fs::write(s.ws.join("zz-target.md"), [0xff, 0xfe, b'\n']).expect("bad bytes");
                git(&s.ws, &["add", "-A"]);
                s.write("zz-target.md", TARGET);
            },
            &["notes/a.md", "zz-target.md"],
            0,
            1,
        ),
        (
            "a page outside the hash domain whose spelling is another page's alias",
            &|s| {
                respell(s, ".private/zz-target");
                s.write(".private/zz-target.md", "# Other\n");
                s.write(
                    "zz-target.md",
                    &format!("---\naliases: [.private/zz-target]\n---\n{TARGET}"),
                );
                commit_all(&s.ws, "alias");
            },
            &["notes/a.md"],
            0,
            0,
        ),
        (
            "a target spelled from the current directory",
            &|s| {
                respell(s, "./zz-target");
                commit_all(&s.ws, "respell");
            },
            &["notes/a.md"],
            1,
            1,
        ),
        (
            "a target spelled with an empty segment",
            &|s| {
                rename(s, "docs/zz-target.md");
                respell(s, "docs//zz-target");
                commit_all(&s.ws, "respell");
            },
            &["notes/a.md"],
            1,
            1,
        ),
        (
            "a target spelled through a parent directory",
            &|s| {
                respell(s, "notes/../zz-target");
                commit_all(&s.ws, "respell");
            },
            &["notes/a.md"],
            1,
            1,
        ),
        (
            "a target spelled out of the workspace",
            &|s| {
                respell(s, "../ws/zz-target");
                commit_all(&s.ws, "respell");
            },
            &["notes/a.md"],
            1,
            1,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, change, paths, plain, gate) in cases {
        let s = Sandbox::new();
        git(&s.ws, &["init", "-q"]);
        s.write("zz-target.md", TARGET);
        commit_all(&s.ws, "seed");
        let pin = s.run(&["pin", "notes/a.md", "zz-target.md#Target/Rule"]);
        assert_eq!(pin.status.code(), Some(0), "{case}: {}", text(&pin));
        commit_all(&s.ws, "pin");
        change(&s);

        let mut check = |lane: &str, verb: &[&str], expected: i32| {
            let out = s.run(verb);
            if out.status.code() != Some(expected) {
                wrong.push(format!(
                    "{case}, {lane} {verb:?}: want {expected}, got {:?}\n{}",
                    out.status.code(),
                    text(&out)
                ));
            }
        };
        let scoped = [&["check", "--"][..], paths].concat();
        let scoped_gate = [&["check", "--commit-gate", "--"][..], paths].concat();
        check("whole", &["check"], *plain);
        check("whole", &["check", "--commit-gate"], *gate);
        check("daemon", &scoped, *plain);
        check("daemon", &scoped_gate, *gate);
        common::reap_daemon(&s.home, &s.cache_home);
        check("disk", &scoped, *plain);
        check("disk", &scoped_gate, *gate);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Looking up a moved target costs what the target costs: a daemon that holds
/// the workspace spares the walk of its names, and git runs as often beside
/// many changed files as beside none.
#[cfg(unix)]
#[test]
fn scoped_lookup_does_not_grow_with_the_workspace() {
    const WALK: &str = "phase=check.resolve.walk";
    const GATE: &[&str] = &["check", "--commit-gate", "--", "notes/a.md"];
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("zz-target.md", "# Target\n\n## Rule\n\nv1\n");
    for n in 0..12 {
        s.write(&format!("busy/{n}.md"), "v1\n");
        s.write(&format!("busy/{n}.txt"), "v1\n");
    }
    commit_all(&s.ws, "seed");
    let pin = s.run(&["pin", "notes/a.md", "zz-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    commit_all(&s.ws, "pin");
    std::fs::create_dir_all(s.ws.join("docs")).expect("mkdir");
    std::fs::rename(s.ws.join("zz-target.md"), s.ws.join("docs/zz-target.md")).expect("move");
    git(&s.ws, &["add", "-A"]);

    // The `git` in this directory writes a line for each run of the real one.
    let counted = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/counted-git");
    let log = s.tmp.path().join("git.log");
    let log_env = log.to_str().expect("utf-8 path");
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("find git");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_owned();
    let path = format!("{counted}:{}", std::env::var("PATH").unwrap_or_default());
    let gate = || {
        let _ = std::fs::remove_file(&log);
        let out = s.run_with(
            GATE,
            &[
                ("PATH", &path),
                ("COUNTED_GIT_LOG", log_env),
                ("COUNTED_GIT_REAL", &real),
                ("MRD_TIMING", "1"),
            ],
        );
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let runs = std::fs::read_to_string(&log)
            .expect("git log")
            .lines()
            .count();
        (text(&out), runs)
    };

    // On a loaded host one question can outlast its wait, and the disk answers.
    let warm = s.run(&["sql", "SELECT 1"]);
    assert_eq!(warm.status.code(), Some(0), "{}", text(&warm));
    let answers: Vec<String> = (0..3).map(|_| gate().0).collect();
    assert!(
        answers.iter().any(|said| !said.contains(WALK)),
        "the daemon's names spare the walk: {}",
        answers.join("\n")
    );

    let (_, quiet) = gate();
    for n in 0..12 {
        s.write(&format!("busy/{n}.md"), "v2\n");
        s.write(&format!("busy/{n}.txt"), "v2\n");
    }
    let (_, busy) = gate();
    assert_eq!(quiet, busy, "git runs beside 0 and beside 24 changed files");

    common::reap_daemon(&s.home, &s.cache_home);
    let (said, _) = gate();
    assert!(
        said.contains(WALK),
        "with no daemon the disk answers: {said}"
    );
}

/// A page of a mounted root this process cannot read is a finding of the pin
/// that names it, not a failed run: the scoped check answers as the whole one.
#[cfg(unix)]
#[test]
fn scoped_check_reports_an_unreadable_mounted_page_like_the_whole_check() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Sandbox::new();
    let ext = s.tmp.path().join("ext");
    std::fs::create_dir_all(&ext).expect("ext");
    std::fs::write(
        ext.join("MERIDIAN.md"),
        "---\ntype: meridian-root\nversion: 1\nname: ext\n---\n\n# Ext\n",
    )
    .expect("ext anchor");
    std::fs::write(ext.join("source.md"), "# Source\n\n## Rule\n\nv1\n").expect("source");
    std::fs::write(
        s.home.join("MERIDIAN.md"),
        format!(
            "---\ntype: meridian-config\nversion: 1\n---\n# mounts\n\n```meridian-mount\n\
             name: ext\npath: {}\n```\n",
            ext.display()
        ),
    )
    .expect("home anchor");
    git(&s.ws, &["init", "-q"]);
    git(&ext, &["init", "-q"]);
    commit_all(&ext, "seed");
    let pin = s.run(&["pin", "notes/a.md", "ext:source.md#Source/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    // `mrd pin` writes the target anchor into `ext/source.md`; commit that
    // anchored blob in `ext` so it is anchored before `chmod 0000`.
    commit_all(&ext, "anchor");
    commit_all(&s.ws, "pin");
    common::reap_daemon(&s.home, &s.cache_home);

    let page = ext.join("source.md");
    std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let whole = s.run(&["check", "--json"]);
    let scoped = s.run(&["check", "--json", "--", "notes/a.md"]);
    std::fs::set_permissions(&page, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let pins = |out: &Output| {
        let json: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("no report ({e}): {}", text(out)));
        json["pins"].clone()
    };
    assert_eq!(whole.status.code(), Some(1), "whole: {}", text(&whole));
    assert_eq!(scoped.status.code(), Some(1), "scoped: {}", text(&scoped));
    assert_eq!(pins(&whole), pins(&scoped));
}

#[test]
fn commit_gate_with_inherited_git_dir_checks_mounted_root_in_its_own_repo() {
    let s = Sandbox::new();
    let ext = s.tmp.path().join("ext");
    std::fs::create_dir_all(&ext).expect("ext");
    std::fs::write(
        ext.join("MERIDIAN.md"),
        "---\ntype: meridian-root\nversion: 1\nname: ext\n---\n\n# Ext\n",
    )
    .expect("ext anchor");
    std::fs::write(
        ext.join("source.md"),
        "# Source\n\n## Rule\n\nv1\n\n## Other\n\nx\n",
    )
    .expect("source");
    std::fs::write(
        s.home.join("MERIDIAN.md"),
        format!(
            "---\ntype: meridian-config\nversion: 1\n---\n# mounts\n\n```meridian-mount\n\
             name: ext\npath: {}\n```\n",
            ext.display()
        ),
    )
    .expect("home anchor");

    git(&s.ws, &["init", "-q"]);
    git(&ext, &["init", "-q"]);
    commit_all(&ext, "seed");
    let pin = s.run(&["pin", "notes/a.md", "ext:source.md#Source/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "pin: {}", text(&pin));
    // `mrd pin` writes the target anchor into `ext/source.md`; commit that
    // anchored blob in `ext` before moving `ext`'s live file past it.
    commit_all(&ext, "anchor");
    commit_all(&s.ws, "pin");
    // Move ext's live file past the pinned blob without drifting the pinned section,
    // so ext's object store (not its live hash) must answer that the blob is anchored.
    let updated = format!(
        "{}y\n",
        std::fs::read_to_string(ext.join("source.md")).expect("read source")
    );
    std::fs::write(ext.join("source.md"), updated).expect("write source");
    commit_all(&ext, "other section");

    let wt = s.tmp.path().join("wt");
    git(
        &s.ws,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-check",
            wt.to_str().expect("utf-8"),
        ],
    );
    common::reap_daemon(&s.home, &s.cache_home);

    let main_gd = s.ws.join(".git");
    let wt_gd = s.ws.join(".git/worktrees/wt");
    let wt_idx = wt_gd.join("index");

    for args in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let plain = s.run(args);
        assert_eq!(plain.status.code(), Some(0), "plain: {}", text(&plain));

        let with_gd = s.run_with(args, &[("GIT_DIR", main_gd.to_str().expect("utf-8"))]);
        assert_eq!(
            with_gd.status.code(),
            Some(0),
            "with GIT_DIR ({args:?}): {}",
            text(&with_gd)
        );

        let from_wt = s.run_in(
            &wt,
            args,
            &[
                ("GIT_DIR", wt_gd.to_str().expect("utf-8")),
                ("GIT_INDEX_FILE", wt_idx.to_str().expect("utf-8")),
            ],
        );
        assert_eq!(
            from_wt.status.code(),
            Some(0),
            "linked worktree ({args:?}): {}",
            text(&from_wt)
        );
    }
}

#[test]
fn commit_gate_in_linked_worktree_reads_partial_commit_index() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("local.md", "# Local\n\n## Rule\n\nv1\n");
    commit_all(&s.ws, "seed");
    let wt = s.tmp.path().join("wt");
    git(
        &s.ws,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-partial",
            wt.to_str().expect("utf-8"),
        ],
    );
    let local_pin = s.run_in(&wt, &["pin", "notes/a.md", "local.md#Local/Rule"], &[]);
    assert_eq!(local_pin.status.code(), Some(0), "{}", text(&local_pin));
    commit_all(&wt, "pin local");

    let wt_gd = s.ws.join(".git/worktrees/wt");
    let wt_idx = wt_gd.join("index");
    let tmp_idx = wt_gd.join("next-index-test.lock");
    std::fs::copy(&wt_idx, &tmp_idx).expect("copy index");
    std::fs::write(wt.join("local.md"), "# Local\n\n## Rule\n\nv2\n").expect("drift local");
    let stage_tmp = Command::new("git")
        .arg("-C")
        .arg(&wt)
        .args(["add", "local.md"])
        .env("GIT_INDEX_FILE", &tmp_idx)
        .status()
        .expect("git add into tmp index");
    assert!(stage_tmp.success());
    std::fs::write(wt.join("local.md"), "# Local\n\n## Rule\n\nv1\n").expect("restore local");
    common::reap_daemon(&s.home, &s.cache_home);

    for args in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let clean = s.run_in(&wt, args, &[]);
        assert_eq!(clean.status.code(), Some(0), "clean wt: {}", text(&clean));

        let partial = s.run_in(
            &wt,
            args,
            &[
                ("GIT_DIR", wt_gd.to_str().expect("utf-8")),
                ("GIT_INDEX_FILE", tmp_idx.to_str().expect("utf-8")),
            ],
        );
        assert_eq!(
            partial.status.code(),
            Some(1),
            "partial commit temp index must be read ({args:?}): {}",
            text(&partial)
        );
    }
}

#[test]
fn commit_gate_reads_the_index_under_literal_pathspecs() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("zz-target.md", "# Target\n\n## Rule\n\nv1\n");
    commit_all(&s.ws, "seed");
    let pin = s.run(&["pin", "notes/a.md", "zz-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    s.write("zz-target.md", "# Target\n\n## Rule\n\nv2\n");
    commit_all(&s.ws, "drift");
    let holder = std::fs::read_to_string(s.ws.join("notes/a.md")).expect("read holder");
    s.write("notes/a.md", &format!("{holder}\nunstaged\n"));
    common::reap_daemon(&s.home, &s.cache_home);

    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        assert_eq!(s.run(verb).status.code(), Some(1));
        let literal = s.run_with(verb, &[("GIT_LITERAL_PATHSPECS", "1")]);
        assert_eq!(
            literal.status.code(),
            Some(1),
            "literal pathspecs ({verb:?}): {}",
            text(&literal)
        );
    }
}

#[test]
fn commit_gate_in_nested_workspace_handles_inherited_git_dir() {
    let s = Sandbox::new();
    let repo = s.tmp.path().join("nested-repo");
    let ws = repo.join("ws");
    std::fs::create_dir_all(ws.join("notes")).expect("mkdir");
    std::fs::write(
        ws.join("MERIDIAN.md"),
        "---\ntype: meridian-root\nversion: 1\nname: nested-ws\n---\n\n# Nested\n",
    )
    .expect("anchor");
    std::fs::write(ws.join("notes/a.md"), "---\ntags: [note]\n---\n\n# a\n").expect("a");
    std::fs::write(ws.join("zz-target.md"), "# Target\n\n## Rule\n\nv1\n").expect("target");
    git(&repo, &["init", "-q"]);
    commit_all(&repo, "seed");

    let ws_str = ws.to_str().expect("utf-8");
    let pin = s.run_in(
        &ws,
        &["pin", "notes/a.md", "zz-target.md#Target/Rule"],
        &[("MERIDIAN_WORKSPACE", ws_str)],
    );
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    std::fs::write(ws.join("zz-target.md"), "# Target\n\n## Rule\n\nv2\n").expect("drift");
    commit_all(&repo, "drift");
    let holder = std::fs::read_to_string(ws.join("notes/a.md")).expect("read holder");
    std::fs::write(ws.join("notes/a.md"), format!("{holder}\nunstaged\n")).expect("unstaged");
    common::reap_daemon(&s.home, &s.cache_home);

    let gd = repo.join(".git");
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let plain = s.run_in(&ws, verb, &[("MERIDIAN_WORKSPACE", ws_str)]);
        assert_eq!(
            plain.status.code(),
            Some(1),
            "nested plain ({verb:?}): {}",
            text(&plain)
        );
        let with_gd = s.run_in(
            &ws,
            verb,
            &[
                ("MERIDIAN_WORKSPACE", ws_str),
                ("GIT_DIR", gd.to_str().expect("utf-8")),
            ],
        );
        assert_eq!(
            with_gd.status.code(),
            Some(1),
            "nested with GIT_DIR ({verb:?}): {}",
            text(&with_gd)
        );
    }
}

#[test]
fn commit_gate_ignores_inherited_glob_noglob_and_icase_pathspecs() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("zz-target.md", "# Target\n\n## Rule\n\nv1\n");
    commit_all(&s.ws, "seed");
    let pin = s.run(&["pin", "notes/a.md", "zz-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    commit_all(&s.ws, "pin");
    common::reap_daemon(&s.home, &s.cache_home);

    for var in [
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        for verb in [
            &["check", "--commit-gate"][..],
            &["check", "--commit-gate", "--", "notes/a.md"],
        ] {
            let out = s.run_with(verb, &[(var, "1")]);
            assert_eq!(
                out.status.code(),
                Some(0),
                "clean pin under {var}=1 ({verb:?}): {}",
                text(&out)
            );
        }
    }
}

#[test]
fn commit_gate_anchors_staged_target_from_index_not_disk() {
    // E1: target edited to v2, pinned, both staged, then target edited on disk
    // to v3 (unstaged). The index still holds v2, so committing WILL anchor v2:
    // --commit-gate must PASS (exit 0) for both whole and scoped checks.
    {
        let s = Sandbox::new();
        git(&s.ws, &["init", "-q"]);
        s.write(
            "source.md",
            "# Source\n\n## Rule\n\nbody\n\n## Notes\n\nv1\n",
        );
        commit_all(&s.ws, "seed");
        s.write(
            "source.md",
            "# Source\n\n## Rule\n\nbody\n\n## Notes\n\nv2\n",
        );
        let pin = s.run(&["pin", "notes/a.md", "source.md#Source/Rule"]);
        assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
        git(&s.ws, &["add", "source.md", "notes/a.md"]);
        s.write(
            "source.md",
            "# Source\n\n## Rule\n\nbody\n\n## Notes\n\nv3\n",
        );
        common::reap_daemon(&s.home, &s.cache_home);

        for verb in [
            &["check", "--commit-gate"][..],
            &["check", "--commit-gate", "--", "notes/a.md"],
        ] {
            let out = s.run(verb);
            assert_eq!(
                out.status.code(),
                Some(0),
                "E1: staged target matches pin despite later disk edit ({verb:?}): {}",
                text(&out)
            );
        }
    }

    // E2: target edited to v2 (outside pinned section), pinned, ONLY holder
    // staged (index still holds v1). Committing will NOT anchor v2:
    // --commit-gate must REFUSE (exit 1) for both whole and scoped checks.
    {
        let s = Sandbox::new();
        git(&s.ws, &["init", "-q"]);
        s.write(
            "source.md",
            "# Source\n\n## Rule\n\nbody\n\n## Notes\n\nv1\n",
        );
        commit_all(&s.ws, "seed");
        s.write(
            "source.md",
            "# Source\n\n## Rule\n\nbody\n\n## Notes\n\nv2\n",
        );
        let pin = s.run(&["pin", "notes/a.md", "source.md#Source/Rule"]);
        assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
        git(&s.ws, &["add", "notes/a.md"]);
        common::reap_daemon(&s.home, &s.cache_home);

        for verb in [
            &["check", "--commit-gate"][..],
            &["check", "--commit-gate", "--", "notes/a.md"],
        ] {
            let out = s.run(verb);
            assert_eq!(
                out.status.code(),
                Some(1),
                "E2: unstaged target edit must not pass --commit-gate ({verb:?}): {}",
                text(&out)
            );
        }
    }
}

#[test]
fn commit_gate_refuses_untracked_target_when_index_coincides() {
    // E3: brand-new untracked target pinned, ONLY holder staged (Interval::Coincides).
    // Plain `check` still passes on the worktree, while `--commit-gate` must
    // REFUSE until the target is staged too.
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    commit_all(&s.ws, "seed");
    s.write("untracked-target.md", "# Target\n\n## Rule\n\nbody\n");
    let pin = s.run(&["pin", "notes/a.md", "untracked-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    git(&s.ws, &["add", "notes/a.md"]);
    common::reap_daemon(&s.home, &s.cache_home);

    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "E3: plain worktree check still accepts pre-add target: {}",
        text(&plain)
    );
    for verb in [
        &["check", "--commit-gate", "--json"][..],
        &["check", "--commit-gate", "--json", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "E3: untracked target must refuse under --commit-gate ({verb:?}): {}",
            text(&out)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
        assert_eq!(
            json["pins"]["anchoring"]["orphaned"],
            serde_json::json!([]),
            "E3: worktree report stays clean ({verb:?}): {json}"
        );
        assert_eq!(
            json["interval"]["state"], "diverges",
            "E3: untracked target promotes staged divergence ({verb:?}): {json}"
        );
        assert_eq!(
            json["commit_gate"]["gated_interval"], "staged",
            "E3: gate names staged interval ({verb:?}): {json}"
        );
        assert_eq!(
            json["interval"]["staged"]["pins"]["anchoring"]["orphaned"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "E3: orphan belongs to staged report ({verb:?}): {json}"
        );
    }

    git(&s.ws, &["add", "untracked-target.md"]);
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "E3: once target is staged, --commit-gate passes ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_ignores_untracked_or_omitted_wip_holders() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n");
    commit_all(&s.ws, "seed");

    // Untracked WIP holder pinning an untracked target must not block an
    // unrelated commit — neither under Interval::Coincides nor Interval::Diverges.
    s.write("wip-target.md", "# Target\n\n## Rule\n\nbody\n");
    s.write("notes/wip.md", "---\ntags: [note]\n---\n\n# wip\n");
    let pin = s.run(&["pin", "notes/wip.md", "wip-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));

    s.write("notes/a.md", "---\ntags: [note]\n---\n\n# a\n\nupdated\n");
    git(&s.ws, &["add", "notes/a.md"]);
    common::reap_daemon(&s.home, &s.cache_home);

    let coincides = s.run(&["check", "--commit-gate"]);
    assert_eq!(
        coincides.status.code(),
        Some(0),
        "untracked WIP holder must not block unrelated commit (coincides): {}",
        text(&coincides)
    );

    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n\nunstaged\n");
    let diverges = s.run(&["check", "--commit-gate"]);
    assert_eq!(
        diverges.status.code(),
        Some(0),
        "untracked WIP holder must not block unrelated commit (diverges): {}",
        text(&diverges)
    );

    // Partial pathspec commit: `notes/wip.md` and `wip-target.md` are staged in
    // the real index, but a temporary GIT_INDEX_FILE for `git commit -- notes/a.md`
    // omits both. The gate reading that temporary index must pass.
    let tmp_idx = s.ws.join(".git/next-index-partial.lock");
    std::fs::copy(s.ws.join(".git/index"), &tmp_idx).expect("copy index before staging wip");
    git(&s.ws, &["add", "notes/wip.md", "wip-target.md"]);
    common::reap_daemon(&s.home, &s.cache_home);

    let partial = s.run_with(
        &["check", "--commit-gate"],
        &[("GIT_INDEX_FILE", tmp_idx.to_str().expect("utf-8"))],
    );
    assert_eq!(
        partial.status.code(),
        Some(0),
        "partial commit temp index omitting new holder+target must pass: {}",
        text(&partial)
    );
}

#[test]
#[allow(clippy::too_many_lines)] // covers Row G1: untracked red/grey/foreign/require-pins + partial commit
fn commit_gate_excludes_unindexed_holders_on_claim_plane() {
    let s = Sandbox::new();
    let ext = s.tmp.path().join("ext");
    std::fs::create_dir_all(&ext).expect("mkdir ext");
    std::fs::write(
        ext.join("MERIDIAN.md"),
        "---\ntype: meridian-root\nversion: 1\nname: ext\n---\n\n# Ext\n",
    )
    .expect("ext root");
    std::fs::write(ext.join("spec.md"), "# Spec\n\n## Law\n\nv1\n").expect("ext spec");
    git(&ext, &["init", "-q"]);
    commit_all(&ext, "seed ext");
    std::fs::write(
        s.home.join("MERIDIAN.md"),
        format!(
            "---\ntype: meridian-config\nversion: 1\n---\n\n# This machine\n\n\
             ```meridian-mount\nname: ext\npath: {}\n```\n",
            ext.display()
        ),
    )
    .expect("home mounts");

    git(&s.ws, &["init", "-q"]);
    s.write("source.md", "# Source\n\n## Rule\n\nv1\n");
    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n");
    commit_all(&s.ws, "seed");

    // 1. `--require-pins`: an untracked WIP holder with a green pin to a HEAD-anchored
    //    target must NOT satisfy `--require-pins` when no committed holder declares pins.
    s.write(
        "notes/wip-green.md",
        "---\ntags: [note]\n---\n\n# wip green\n",
    );
    let pin_green = s.run(&["pin", "notes/wip-green.md", "source.md#Source/Rule"]);
    assert_eq!(pin_green.status.code(), Some(0), "{}", text(&pin_green));
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate", "--require-pins", "--json"][..],
        &[
            "check",
            "--commit-gate",
            "--require-pins",
            "--json",
            "--",
            "notes/",
        ],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "untracked WIP holder must not satisfy --require-pins ({verb:?}): {}",
            text(&out)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
        assert_eq!(
            json["commit_gate"]["verdict"], "no-pin-coverage",
            "expected no-pin-coverage ({verb:?}): {json}"
        );
    }

    // 2. Untracked WIP holders with:
    //    - a RED (drifted) pin to a HEAD-anchored target (pending==0, never==0),
    //    - a GREY (lock-refused) corrupt block,
    //    - a mounted foreign-root pin with an orphaned blob
    //    must NOT refuse unrelated `--commit-gate` commits under either Coincides or Diverges.
    s.write("notes/wip-red.md", "---\ntags: [note]\n---\n\n# wip red\n");
    let pin_red = s.run(&["pin", "notes/wip-red.md", "source.md#Source/Rule"]);
    assert_eq!(pin_red.status.code(), Some(0), "{}", text(&pin_red));
    // Mutate the recorded fingerprint in notes/wip-red.md so it is RED (content-drifted)
    // while source.md stays clean at HEAD (pending==0, never==0).
    let red_body = std::fs::read_to_string(s.ws.join("notes/wip-red.md")).expect("read wip-red");
    let fp_start = red_body.find("fp1.span2.b3.").expect("fp1 token");
    let fp_hex_start = fp_start + "fp1.span2.b3.".len();
    let replacement_char = if &red_body[fp_hex_start..=fp_hex_start] == "0" {
        "1"
    } else {
        "0"
    };
    let mut drifted_body = red_body.clone();
    drifted_body.replace_range(fp_hex_start..=fp_hex_start, replacement_char);
    s.write("notes/wip-red.md", &drifted_body);

    s.write(
        "notes/wip-grey.md",
        "# wip grey\n\n```meridian-lock\nnot valid lock syntax ::::\n```\n",
    );

    // Mounted foreign-root orphan on an untracked WIP holder.
    std::fs::write(ext.join("spec.md"), "# Spec\n\n## Law\n\nuncommitted B\n").expect("ext v2");
    s.write("notes/wip-ext.md", "# wip ext\n");
    let pin_ext = s.run(&["pin", "notes/wip-ext.md", "ext:spec.md#Spec/Law"]);
    assert_eq!(pin_ext.status.code(), Some(0), "{}", text(&pin_ext));
    std::fs::write(ext.join("spec.md"), "# Spec\n\n## Law\n\noverwritten C\n").expect("ext v3");
    common::reap_daemon(&s.home, &s.cache_home);

    // Worktree check MUST still report the red/grey/orphan findings (truthful to disk).
    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(1),
        "plain worktree check must still see untracked WIP findings: {}",
        text(&plain)
    );

    // Coincides: no tracked path diverged.
    for verb in [
        &["check", "--commit-gate", "--json"][..],
        &["check", "--commit-gate", "--json", "--", "notes/"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked red/grey/foreign WIP holders must not block clean commit ({verb:?}): {}",
            text(&out)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
        assert_eq!(json["commit_gate"]["gated_interval"], "staged");
        assert_eq!(json["commit_gate"]["permits"], true);
    }

    // Diverges: edit a tracked file without staging.
    s.write(
        "notes/b.md",
        "---\ntags: [note]\n---\n\n# b\n\nunstaged edit\n",
    );
    for verb in [
        &["check", "--commit-gate", "--json"][..],
        &["check", "--commit-gate", "--json", "--", "notes/"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked red/grey/foreign WIP holders must not block diverged commit ({verb:?}): {}",
            text(&out)
        );
    }

    // 3. Partial pathspec commit `git commit -- notes/a.md`:
    //    `notes/wip-partial.md` is newly staged in `.git/index` pinning `source.md` at v2,
    //    while git's temporary GIT_INDEX_FILE reverts `source.md` to HEAD (v1) and omits
    //    `notes/wip-partial.md`. Both unscoped and scoped `--commit-gate` must PASS.
    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n");
    for f in [
        "notes/wip-green.md",
        "notes/wip-red.md",
        "notes/wip-grey.md",
        "notes/wip-ext.md",
    ] {
        std::fs::remove_file(s.ws.join(f)).expect("rm wip");
    }
    s.write("notes/a.md", "---\ntags: [note]\n---\n\n# a\n\nupdated a\n");
    git(&s.ws, &["add", "notes/a.md"]);
    let tmp_idx = s.ws.join(".git/next-index-partial-claim.lock");
    std::fs::copy(s.ws.join(".git/index"), &tmp_idx).expect("snapshot temp index with source v1");

    s.write("source.md", "# Source\n\n## Rule\n\nv2 staged\n");
    s.write(
        "notes/wip-partial.md",
        "---\ntags: [note]\n---\n\n# wip partial\n",
    );
    let pin_partial = s.run(&["pin", "notes/wip-partial.md", "source.md#Source/Rule"]);
    assert_eq!(pin_partial.status.code(), Some(0), "{}", text(&pin_partial));
    git(&s.ws, &["add", "source.md", "notes/wip-partial.md"]);
    common::reap_daemon(&s.home, &s.cache_home);

    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/"],
    ] {
        let out = s.run_with(
            verb,
            &[("GIT_INDEX_FILE", tmp_idx.to_str().expect("utf-8"))],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "partial commit temp index omitting newly staged holder while reverting target to HEAD must pass ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_refuses_untracked_target_even_when_blob_exists_in_history() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    let shared_body = "# Target\n\n## Rule\n\nidentical bytes already in git history\n";
    s.write("untracked-target.md", shared_body);
    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n");
    commit_all(&s.ws, "seed");

    // Pin once while tracked so any target-side promotion bytes are committed
    // in git history, then remove the target in a commit and reset notes/a.md.
    let seed_pin = s.run(&["pin", "notes/a.md", "untracked-target.md#Target/Rule"]);
    assert_eq!(seed_pin.status.code(), Some(0), "{}", text(&seed_pin));
    let committed_bytes =
        std::fs::read_to_string(s.ws.join("untracked-target.md")).expect("read promoted target");
    git(&s.ws, &["checkout", "--", "notes/a.md"]);
    git(&s.ws, &["add", "untracked-target.md"]);
    git(
        &s.ws,
        &["commit", "-q", "-m", "anchor promoted target blob"],
    );
    git(&s.ws, &["rm", "-q", "untracked-target.md"]);
    git(&s.ws, &["commit", "-q", "-m", "remove target"]);

    // Recreate `untracked-target.md` as an UNTRACKED file with the exact same
    // bytes from history, so `repo.reached()` returns `true` (`Anchored`).
    s.write("untracked-target.md", &committed_bytes);
    let pin = s.run(&["pin", "notes/a.md", "untracked-target.md#Target/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    git(&s.ws, &["add", "notes/a.md"]);
    common::reap_daemon(&s.home, &s.cache_home);

    // Worktree check still accepts the target on disk.
    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "plain worktree check sees untracked target on disk: {}",
        text(&plain)
    );

    // Under Coincides: both unscoped and scoped `--commit-gate` must REFUSE exit 1
    // because `untracked-target.md` is absent from the staged commit tree.
    for verb in [
        &["check", "--commit-gate", "--json"][..],
        &["check", "--commit-gate", "--json", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "Row G2: untracked target whose blob exists in history must refuse under Coincides ({verb:?}): {}",
            text(&out)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
        assert_eq!(
            json["pins"]["red"],
            serde_json::json!([]),
            "worktree report stays clean ({verb:?}): {json}"
        );
        assert_eq!(json["interval"]["state"], "diverges", "{verb:?}: {json}");
        assert_eq!(
            json["commit_gate"]["gated_interval"], "staged",
            "{verb:?}: {json}"
        );
        assert_eq!(
            json["interval"]["staged"]["pins"]["red"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "staged claim plane must flag missing untracked target ({verb:?}): {json}"
        );
    }

    // Under Diverges (another tracked file edited unstaged): must ALSO refuse.
    s.write("notes/b.md", "---\ntags: [note]\n---\n\n# b\n\nunstaged\n");
    for verb in [
        &["check", "--commit-gate", "--json"][..],
        &["check", "--commit-gate", "--json", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "Row G2: untracked target whose blob exists in history must refuse under Diverges ({verb:?}): {}",
            text(&out)
        );
        let json: Value = serde_json::from_slice(&out.stdout).expect("check --json");
        assert_eq!(
            json["interval"]["staged"]["pins"]["red"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "staged claim plane must flag missing untracked target under Diverges ({verb:?}): {json}"
        );
    }

    // Once the target IS staged, `--commit-gate` passes.
    git(&s.ws, &["add", "untracked-target.md"]);
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "once target is staged, --commit-gate passes ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn commit_gate_recolors_against_indexed_corpus_and_purges_removed_excluded_holders() {
    // 1. P1 #2 (false green) & P1 #2/#4 (false red on tracked fallback):
    //    `notes/a.md` pins basename `spec` (`archive/spec.md` is tracked).
    //    - When `archive/spec.md` is drifted (RED) and an untracked closer
    //      `notes/spec.md` matches the pin (GREEN on disk), `--commit-gate`
    //      MUST refuse (exit 1) rather than admit the drifted tracked target.
    //    - When `archive/spec.md` is clean (GREEN) and an untracked `spec.md`
    //      at root shadows it, `--commit-gate` MUST pass (exit 0) against the
    //      clean tracked fallback in both unscoped and scoped lanes.
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("archive/spec.md", "# Spec\n\n## Law\n\nv1\n");
    commit_all(&s.ws, "seed");
    let pin = s.run(&["pin", "notes/a.md", "archive/spec.md#Spec/Law"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    // Respell object to bare basename `spec`.
    let a_body = std::fs::read_to_string(s.ws.join("notes/a.md")).expect("read a");
    let basename_body = a_body.replace("archive/spec", "spec");
    assert_ne!(a_body, basename_body);
    s.write("notes/a.md", &basename_body);
    commit_all(&s.ws, "pin by basename");
    let clean_spec = std::fs::read_to_string(s.ws.join("archive/spec.md")).expect("read spec");

    // Case A (false red): tracked `archive/spec.md` is clean, untracked root
    // `spec.md` shadows it on disk. Both unscoped and scoped gates must PASS.
    s.write("spec.md", "# Spec\n\n## Law\n\nuntracked decoy\n");
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked decoy must not shadow clean tracked fallback ({verb:?}): {}",
            text(&out)
        );
    }
    std::fs::remove_file(s.ws.join("spec.md")).expect("rm root decoy");

    // Case B (false green): tracked `archive/spec.md` is drifted, untracked
    // closer `notes/spec.md` holds the old clean bytes (green on disk). Both
    // unscoped and scoped gates must REFUSE (exit 1).
    s.write("archive/spec.md", "# Spec\n\n## Law\n\ndrifted v2\n");
    commit_all(&s.ws, "drift tracked spec");
    s.write("notes/spec.md", &clean_spec);
    common::reap_daemon(&s.home, &s.cache_home);
    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "worktree resolves closer untracked notes/spec.md: {}",
        text(&plain)
    );
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "untracked closer decoy must not mask drifted tracked target ({verb:?}): {}",
            text(&out)
        );
    }

    // 2. P1 #3: `git rm --cached` of an out-of-domain holder with a grey
    //    `lock-refused` block must not gate `--commit-gate` in `assess_scoped`.
    let s2 = Sandbox::new();
    s2.write(
        "meridian/domain.md",
        "---\nversion: 1\nignore:\n  - \"ignored/**\"\n---\n",
    );
    s2.write(
        "ignored/ood-holder.md",
        "# ood\n\n```meridian-lock\nnot valid lock syntax ::::\n```\n",
    );
    git(&s2.ws, &["init", "-q"]);
    commit_all(&s2.ws, "seed ood holder");
    git(&s2.ws, &["rm", "--cached", "-q", "ignored/ood-holder.md"]);
    common::reap_daemon(&s2.home, &s2.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "ignored/ood-holder.md"],
    ] {
        let out = s2.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "git rm --cached out-of-domain holder must not gate --commit-gate ({verb:?}): {}",
            text(&out)
        );
    }

    // 3. R2 P1 #1: an untracked path-matching decoy (`foo.md`) on disk must
    //    NOT suppress alias fallback to a clean tracked page (`canonical.md`
    //    declaring `aliases: [foo]`) in either unscoped or scoped commit-gate.
    let s3 = Sandbox::new();
    git(&s3.ws, &["init", "-q"]);
    s3.write(
        "canonical.md",
        "---\naliases: [foo]\n---\n\n# Canonical\n\n## Rule\n\nv1\n",
    );
    commit_all(&s3.ws, "seed aliased canonical");
    let pin_alias = s3.run(&["pin", "notes/a.md", "canonical.md#Canonical/Rule"]);
    assert_eq!(pin_alias.status.code(), Some(0), "{}", text(&pin_alias));
    let a3 = std::fs::read_to_string(s3.ws.join("notes/a.md")).expect("read a3");
    let a3_alias = a3.replace("canonical", "foo");
    assert_ne!(a3, a3_alias);
    s3.write("notes/a.md", &a3_alias);
    commit_all(&s3.ws, "pin by alias foo");

    // Create untracked path-matching decoy `foo.md` on disk.
    s3.write("foo.md", "# Decoy\n\n## Rule\n\nuntracked decoy\n");
    common::reap_daemon(&s3.home, &s3.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s3.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked path decoy must not suppress tracked alias fallback ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_allows_clean_repo_with_more_than_16_same_basename_files() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    for i in 1..=17 {
        s.write(
            &format!("d{i:02}/plan.md"),
            &format!("# Plan\n\n## Body\n\nplan body {i}\n"),
        );
    }
    s.write("d01/holder.md", "# Holder\n");
    commit_all(&s.ws, "seed 17 plan.md files");

    let pin = s.run(&["pin", "d01/holder.md", "d01/plan.md#Plan/Body"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    let body = std::fs::read_to_string(s.ws.join("d01/holder.md")).expect("read holder");
    let bare = body.replace("d01/plan", "plan");
    assert_ne!(body, bare, "object replacement must apply");
    s.write("d01/holder.md", &bare);
    commit_all(&s.ws, "pin bare basename plan");

    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "d01/holder.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "clean repo with 17 tracked same-basename files must pass ({verb:?}): {}",
            text(&out)
        );
    }

    // Also add an 18th untracked same-basename decoy in a sibling dir so
    // `recolor_indexed_holders_ambient` runs uncapped over >16 indexed targets.
    s.write("d18/plan.md", "# Plan\n\n## Body\n\nuntracked 18th\n");
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "d01/holder.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked 18th decoy over 17 tracked same-basename files must pass ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_allows_staged_target_deleted_unstaged_on_disk() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write("target.md", "# Target\n\n## Body\n\nv1\n");
    s.write("holder.md", "# Holder\n");
    commit_all(&s.ws, "seed target");
    let pin = s.run(&["pin", "holder.md", "target.md#Target/Body"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    commit_all(&s.ws, "pin target");

    // Delete `target.md` unstaged in the worktree; the git index still holds it.
    std::fs::remove_file(s.ws.join("target.md")).expect("rm worktree target");
    common::reap_daemon(&s.home, &s.cache_home);

    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(1),
        "worktree check must see deleted target: {}",
        text(&plain)
    );
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "holder.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "staged target deleted only unstaged on disk must pass ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_catches_staged_drifted_pin_in_excluded_holder() {
    let s = Sandbox::new();
    s.write(
        "meridian/domain.md",
        "---\nversion: 1\nignore:\n  - \"ignored/**\"\n---\n",
    );
    s.write("target.md", "# Target\n\n## Body\n\nv1\n");
    s.write("ignored/ood-holder.md", "# Ood Holder\n");
    git(&s.ws, &["init", "-q"]);
    commit_all(&s.ws, "seed domain and target");

    let pin = s.run(&["pin", "ignored/ood-holder.md", "target.md#Target/Body"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    commit_all(&s.ws, "seed clean ood holder");
    let clean_ood =
        std::fs::read_to_string(s.ws.join("ignored/ood-holder.md")).expect("read clean ood");
    let fp_start = clean_ood.find("fp1.span2.b3.").expect("fp1 token");
    let fp_hex_start = fp_start + "fp1.span2.b3.".len();
    let replacement_char = if &clean_ood[fp_hex_start..=fp_hex_start] == "0" {
        "1"
    } else {
        "0"
    };
    let mut drifted_ood = clean_ood.clone();
    drifted_ood.replace_range(fp_hex_start..=fp_hex_start, replacement_char);
    assert_ne!(clean_ood, drifted_ood);

    // Case A: staged copy has a drifted pin; worktree copy is clean.
    s.write("ignored/ood-holder.md", &drifted_ood);
    git(&s.ws, &["add", "ignored/ood-holder.md"]);
    s.write("ignored/ood-holder.md", &clean_ood);
    common::reap_daemon(&s.home, &s.cache_home);

    let plain = s.run(&["check"]);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "worktree copy is clean: {}",
        text(&plain)
    );
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "ignored/ood-holder.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(1),
            "staged drifted pin in excluded holder must refuse ({verb:?}): {}",
            text(&out)
        );
    }

    // Case B: staged copy is clean; worktree copy has a drifted pin.
    s.write("ignored/ood-holder.md", &clean_ood);
    git(&s.ws, &["add", "ignored/ood-holder.md"]);
    s.write("ignored/ood-holder.md", &drifted_ood);
    common::reap_daemon(&s.home, &s.cache_home);

    let plain_b = s.run(&["check"]);
    assert_eq!(
        plain_b.status.code(),
        Some(1),
        "worktree copy is drifted: {}",
        text(&plain_b)
    );
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "ignored/ood-holder.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "clean staged excluded holder must pass despite drifted worktree ({verb:?}): {}",
            text(&out)
        );
    }
}

#[test]
fn commit_gate_alias_fallback_survives_non_utf8_path_matching_file() {
    let s = Sandbox::new();
    git(&s.ws, &["init", "-q"]);
    s.write(
        "canonical.md",
        "---\naliases: [foo]\n---\n\n# Canonical\n\n## Rule\n\nv1\n",
    );
    s.write("notes/a.md", "# Holder\n");
    commit_all(&s.ws, "seed aliased canonical");

    let pin = s.run(&["pin", "notes/a.md", "canonical.md#Canonical/Rule"]);
    assert_eq!(pin.status.code(), Some(0), "{}", text(&pin));
    let a_body = std::fs::read_to_string(s.ws.join("notes/a.md")).expect("read a");
    let a_alias = a_body.replace("canonical", "foo");
    assert_ne!(a_body, a_alias);
    s.write("notes/a.md", &a_alias);
    commit_all(&s.ws, "pin by alias foo");

    // Case A (assess_scoped Diverges): untracked non-UTF-8 `foo.md` on disk
    // alongside a staged edit to `notes/a.md`.
    std::fs::write(s.ws.join("foo.md"), [0xff_u8, 0xfe, b'\n']).expect("write non-utf8 foo.md");
    s.write("notes/a.md", &format!("{a_alias}\nstaged note\n"));
    git(&s.ws, &["add", "notes/a.md"]);
    s.write("notes/a.md", &a_alias);
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "untracked non-utf8 path decoy must not suppress alias fallback ({verb:?}): {}",
            text(&out)
        );
    }

    // Case B (recolor_indexed_holders_ambient Coincides): tracked non-UTF-8
    // `foo.md` + untracked `sub/foo.md` decoy triggering recolor.
    commit_all(&s.ws, "track non-utf8 foo.md");
    s.write("sub/foo.md", "# Decoy\n\n## Rule\n\nuntracked decoy\n");
    common::reap_daemon(&s.home, &s.cache_home);
    for verb in [
        &["check", "--commit-gate"][..],
        &["check", "--commit-gate", "--", "notes/a.md"],
    ] {
        let out = s.run(verb);
        assert_eq!(
            out.status.code(),
            Some(0),
            "tracked non-utf8 path file must not suppress alias fallback on recolor ({verb:?}): {}",
            text(&out)
        );
    }
}
