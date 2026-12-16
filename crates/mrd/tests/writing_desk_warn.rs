//! End-to-end tests for the non-refusing writing-desk stderr warning on CLI write commands
//! (`put`, `new`, `rm`, `move`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use serde_json::{Value, json};
mod common;

const SESSION_PRESET: &str = r#"---
type: def
defines: session
root: SESSION.md
inputs:
  - "conventions/reviewer-not-owner/CHECK.md@rev-a"
---

# Properties ^properties

- `type` required
- `preset` required

# Template ^template

```record
---
type: session
preset: presets/session.md
id: {{id}}
---

# {{id}}
```
"#;

struct Sandbox {
    #[allow(dead_code)]
    tmp: tempfile::TempDir,
    cache_home: PathBuf,
    home: PathBuf,
    ws: PathBuf,
    marker: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = common::reap_daemon(&self.home, &self.cache_home);
    }
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write resolver script");
    let mut perms = std::fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod +x");
}

fn sandbox() -> Sandbox {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    let resolver = tmp.path().join("desk-of.sh");
    let marker = tmp.path().join("invocations.log");

    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(ws.join(".git")).expect("git anchor");
    std::fs::create_dir_all(ws.join("notes")).expect("notes dir");
    std::fs::create_dir_all(ws.join("presets")).expect("presets dir");

    std::fs::write(
        home.join("MERIDIAN.md"),
        format!(
            "---\ntype: meridian-config\nversion: 1\n---\n\n# Test config\n\n```meridian-mount\nname: test-ws\npath: {}\nvault: test-ws-vault\n```\n",
            ws.display()
        ),
    )
    .expect("home config");

    write_executable(
        &resolver,
        &format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$1\" \"$2\" >> '{}'\ncase \"$2\" in\n  notes/nyc.md) echo 'devstation-nyc-1.tailnet.ts.net' ;;\n  *) echo 'zmax.local' ;;\nesac\n",
            marker.display()
        ),
    );

    let ws_meridian = format!(
        "---\ntype: meridian-root\nversion: 1\nname: test-ws\nwriting-desk-cmd: [\"{}\", \"{{root}}\", \"{{path}}\"]\nwriting-desk-hint: \"Switch to {{desk}} from {{host}} for {{path}}.\"\n---\n\n# Test Workspace\n",
        resolver.display()
    );
    std::fs::write(ws.join("MERIDIAN.md"), ws_meridian).expect("ws MERIDIAN.md");
    std::fs::write(ws.join("presets/session.md"), SESSION_PRESET).expect("preset");
    std::fs::write(ws.join("notes/page.md"), "# Page\n\nold body\n").expect("page");

    let cache_home = tmp.path().join("xdg-cache");
    Sandbox {
        tmp,
        cache_home,
        home,
        ws,
        marker,
    }
}

impl Sandbox {
    fn run_in(&self, cwd: &Path, host: &str, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        common::retry_while_warming(common::WARMING_BUDGET, || {
            let mut cmd = common::mrd_command(&self.home, &self.cache_home);
            cmd.args(args)
                .current_dir(cwd)
                .env("MERIDIAN_CONFIG", self.home.join("MERIDIAN.md"))
                .env("MERIDIAN_DAEMON_BIN", env!("CARGO_BIN_EXE_mrd"))
                .env("MRD_HOST", host)
                .env_remove("MERIDIAN_WORKSPACE")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if stdin_bytes.is_some() {
                cmd.stdin(Stdio::piped());
            } else {
                cmd.stdin(Stdio::null());
            }
            let mut child = cmd.spawn().expect("spawn mrd");
            if let Some(bytes) = stdin_bytes {
                common::feed_stdin(&mut child, bytes);
            }
            child.wait_with_output().expect("wait mrd")
        })
    }

    fn run_with_stdin(&self, host: &str, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        self.run_in(&self.ws, host, args, stdin_bytes)
    }

    fn invocation_count(&self) -> usize {
        std::fs::read_to_string(&self.marker)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

fn parse_json(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not valid JSON ({e}):\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn put_skips_rehearsals_dry_and_validate() {
    let sb = sandbox();
    let forced_edit = serde_json::to_vec(&json!([
        {
            "target": { "hpath": [{ "h": "Page" }] },
            "edit": { "match": { "old": "old body", "new": "v2 body" } }
        }
    ]))
    .expect("json");

    // 1. --dry skips the writing-desk check completely.
    let dry = sb.run_with_stdin(
        "devstation-lax-1",
        &["put", "notes/page.md", "--force", "--dry", "--json"],
        Some(&forced_edit),
    );
    assert_eq!(
        dry.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let _ = parse_json(&dry);
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(
        !dry_err.contains("warning:"),
        "dry must be silent: {dry_err}"
    );
    assert_eq!(sb.invocation_count(), 0, "dry must not spawn resolver");

    // 2. --validate skips the writing-desk check completely (passes cleanly with `if_node_rev`).
    let read_page = sb.run_with_stdin(
        "devstation-lax-1",
        &["read", "notes/page.md", "--json"],
        None,
    );
    assert_eq!(
        read_page.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&read_page.stderr)
    );
    let read_json = parse_json(&read_page);
    let page_row = &read_json["read"]["toc"][0];
    let page_node_rev = ["sec_rev", "node_rev", "rev"]
        .into_iter()
        .find_map(|k| page_row.get(k).and_then(Value::as_str))
        .unwrap_or_else(|| panic!("missing page node_rev in {read_json}"))
        .to_owned();
    let guarded_edit = serde_json::to_vec(&json!([
        {
            "target": { "hpath": [{ "h": "Page" }] },
            "edit": { "match": { "old": "old body", "new": "v2 body" } },
            "if_node_rev": page_node_rev
        }
    ]))
    .expect("json");
    let validate = sb.run_with_stdin(
        "devstation-lax-1",
        &["put", "notes/page.md", "--validate"],
        Some(&guarded_edit),
    );
    assert_eq!(
        validate.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&validate.stderr)
    );
    assert_eq!(
        validate.stdout,
        Vec::<u8>::new(),
        "validate stdout must stay empty"
    );
    let val_err = String::from_utf8_lossy(&validate.stderr);
    assert!(
        !val_err.contains("warning:"),
        "validate must be silent: {val_err}"
    );
    assert_eq!(sb.invocation_count(), 0, "validate must not spawn resolver");
}

#[test]
fn put_warns_on_mismatched_desk_and_is_silent_on_matching_desk() {
    let sb = sandbox();
    let first_edit = serde_json::to_vec(&json!([
        {
            "target": { "hpath": [{ "h": "Page" }] },
            "edit": { "match": { "old": "old body", "new": "v2 body" } }
        }
    ]))
    .expect("json");

    // Real write on mismatched desk: exit 0, valid JSON stdout, warning on stderr.
    let mismatched = sb.run_with_stdin(
        "devstation-lax-1.tailnet.ts.net",
        &["put", "notes/page.md", "--force", "--json"],
        Some(&first_edit),
    );
    assert_eq!(
        mismatched.status.code(),
        Some(0),
        "must not refuse: {}",
        String::from_utf8_lossy(&mismatched.stderr)
    );
    let frame = parse_json(&mismatched);
    assert!(frame.get("put").is_some(), "json frame intact: {frame}");
    let stderr = String::from_utf8_lossy(&mismatched.stderr);
    assert!(
        stderr.contains(
            "mrd: warning: writing to `notes/page.md` on host `devstation-lax-1`, but its writing desk is `zmax` — Switch to zmax from devstation-lax-1 for notes/page.md."
        ),
        "unexpected stderr: {stderr}"
    );
    let on_disk = std::fs::read_to_string(sb.ws.join("notes/page.md")).expect("read page");
    assert!(
        on_disk.contains("v2 body"),
        "write must have landed: {on_disk}"
    );

    // Real write on matching desk (`zmax.local` == `zmax`): exit 0, valid JSON, no warning.
    let second_edit = serde_json::to_vec(&json!([
        {
            "target": { "hpath": [{ "h": "Page" }] },
            "edit": { "match": { "old": "v2 body", "new": "v3 body" } }
        }
    ]))
    .expect("json");
    let matching = sb.run_with_stdin(
        "zmax.local",
        &["put", "notes/page.md", "--force", "--json"],
        Some(&second_edit),
    );
    assert_eq!(
        matching.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&matching.stderr)
    );
    let _ = parse_json(&matching);
    let match_err = String::from_utf8_lossy(&matching.stderr);
    assert!(
        !match_err.contains("warning:"),
        "matching desk must stay silent: {match_err}"
    );
}

#[test]
fn new_warns_on_mismatched_desk_and_skips_dry() {
    let sb = sandbox();

    // `mrd new --dry` stays silent.
    let new_dry = sb.run_with_stdin(
        "devstation-lax-1",
        &["new", "session", "s1", "--dry", "--json"],
        None,
    );
    assert_eq!(new_dry.status.code(), Some(0));
    let _ = parse_json(&new_dry);
    assert!(!String::from_utf8_lossy(&new_dry.stderr).contains("warning:"));

    // `mrd new` real write emits stderr warning while keeping stdout JSON clean.
    let new_live = sb.run_with_stdin(
        "devstation-lax-1",
        &["new", "session", "s1", "--json"],
        None,
    );
    assert_eq!(
        new_live.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&new_live.stderr)
    );
    let _ = parse_json(&new_live);
    let new_err = String::from_utf8_lossy(&new_live.stderr);
    assert!(
        new_err.contains("mrd: warning:") && new_err.contains("`zmax`"),
        "new should warn: {new_err}"
    );
}

#[test]
fn move_and_rm_warn_on_mismatched_desk_and_skip_dry() {
    let sb = sandbox();

    // `mrd move --dry` stays silent.
    let move_dry = sb.run_with_stdin(
        "devstation-lax-1",
        &["move", "notes/page.md", "notes/nyc.md", "--dry", "--json"],
        None,
    );
    assert_eq!(
        move_dry.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&move_dry.stderr)
    );
    let _ = parse_json(&move_dry);
    assert!(!String::from_utf8_lossy(&move_dry.stderr).contains("warning:"));

    // `mrd move` across two distinct remote desks (`zmax` and `devstation-nyc-1`) warns for both.
    let move_live = sb.run_with_stdin(
        "devstation-lax-1",
        &["move", "notes/page.md", "notes/nyc.md", "--json"],
        None,
    );
    assert_eq!(
        move_live.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&move_live.stderr)
    );
    let _ = parse_json(&move_live);
    let move_err = String::from_utf8_lossy(&move_live.stderr);
    assert!(
        move_err.contains("`zmax`") && move_err.contains("`devstation-nyc-1`"),
        "move should warn for both remote desks: {move_err}"
    );

    // Read file_rev of `notes/nyc.md`, then verify `mrd rm --dry` is silent and `mrd rm` warns.
    let read = sb.run_with_stdin(
        "devstation-lax-1",
        &["read", "notes/nyc.md", "--json"],
        None,
    );
    assert_eq!(read.status.code(), Some(0));
    let rev = parse_json(&read)["read"]["file_rev"]
        .as_str()
        .expect("file_rev")
        .to_owned();

    let rm_dry = sb.run_with_stdin(
        "devstation-lax-1",
        &["rm", "notes/nyc.md", "--rev", &rev, "--dry", "--json"],
        None,
    );
    assert_eq!(rm_dry.status.code(), Some(0));
    let _ = parse_json(&rm_dry);
    assert!(!String::from_utf8_lossy(&rm_dry.stderr).contains("warning:"));

    let rm_live = sb.run_with_stdin(
        "devstation-lax-1",
        &["rm", "notes/nyc.md", "--rev", &rev, "--json"],
        None,
    );
    assert_eq!(
        rm_live.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rm_live.stderr)
    );
    let _ = parse_json(&rm_live);
    let rm_err = String::from_utf8_lossy(&rm_live.stderr);
    assert!(
        rm_err.contains("mrd: warning:") && rm_err.contains("`devstation-nyc-1`"),
        "rm should warn: {rm_err}"
    );
}

#[test]
fn rooted_put_resolves_target_workspace_and_stripped_rel_path() {
    let sb = sandbox();
    // Run from a distinct workspace (with no writing-desk-cmd) targeting `test-ws:notes/page.md`
    // to prove the check reads `<target-ws>/MERIDIAN.md` and strips the `root:` prefix.
    let other_ws = sb.tmp.path().join("other-ws");
    std::fs::create_dir_all(other_ws.join(".git")).expect("other-ws git anchor");

    let edit = serde_json::to_vec(&json!([
        {
            "target": { "hpath": [{ "h": "Page" }] },
            "edit": { "match": { "old": "old body", "new": "rooted body" } }
        }
    ]))
    .expect("json");

    let out = sb.run_in(
        &other_ws,
        "devstation-lax-1",
        &["put", "test-ws:notes/page.md", "--force", "--json"],
        Some(&edit),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frame = parse_json(&out);
    assert!(frame.get("put").is_some(), "json frame intact: {frame}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "mrd: warning: writing to `notes/page.md` on host `devstation-lax-1`, but its writing desk is `zmax` — Switch to zmax from devstation-lax-1 for notes/page.md."
        ),
        "unexpected stderr: {stderr}"
    );

    let log = std::fs::read_to_string(&sb.marker).expect("read marker log");
    let canonical_ws = std::fs::canonicalize(&sb.ws).expect("canonical ws");
    let expected = format!("{}|notes/page.md", canonical_ws.display());
    assert!(
        log.lines().any(|line| line == expected),
        "resolver should receive mounted root and stripped rel path; expected `{expected}`, got:\n{log}"
    );
}
