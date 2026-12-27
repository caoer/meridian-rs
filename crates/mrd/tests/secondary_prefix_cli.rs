//! CLI / check / links propagation gates for `secondary:` prefixes:
//! 1. `mrd check <holder>` bounded lane honors `secondary:` on a mounted root
//!    (both in `meridian/domain.md` and `mdfs_config.yaml`).
//! 2. `mrd check --staged` honors `secondary:` when `meridian/domain.md` is
//!    self-ignored.
//! 3. `mrd links --no-daemon` (in-process lane) honors `secondary:` from
//!    `mdfs_config.yaml`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

fn mrd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mrd"))
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_mrd(ws: &Path, config: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(mrd_bin())
        .current_dir(ws)
        .env("MERIDIAN_CONFIG", config)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("MERIDIAN_DAEMON_BIN", "/nonexistent/mrd-daemon")
        .env("MRD_DRAIN_COLD_BUILDS", "30")
        .args(args)
        .output()
        .expect("mrd")
}

fn git_blob_oid(dir: &Path, rel: &str) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["hash-object", rel])
        .output()
        .expect("git hash-object");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn anchor_fp(raw: &str, anchor_id: &str) -> String {
    let doc = model::build(raw.to_owned(), syntax::parse(raw));
    let target = model::resolve(&doc, &model::Ref::anchor(anchor_id.to_owned()).unwrap())
        .expect("anchor resolves");
    model::fingerprint::fingerprint_span(
        &doc,
        &target.span,
        model::fingerprint::removals_slice(&doc),
    )
    .expect("span")
    .into_string()
}

fn pin_block(object: &str, oid: &str, anchor_id: &str, fp: &str) -> String {
    let mut l = lock::Lock::new();
    l.upsert_pin(lock::PinEntry::new(
        object,
        oid,
        lock::Selector::Path(vec![format!("^{anchor_id}")]),
        fp,
    ));
    format!("{}\n", lock::render(&l))
}

#[test]
fn mrd_check_bounded_lane_honors_mounted_root_secondary_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(other.join("active/nested/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(other.join("old")).unwrap();
    std::fs::create_dir_all(other.join("meridian")).unwrap();

    let live_raw = "# Live\n\nFresh bytes. ^n1\n";
    let old_raw = "# Old\n\nStale bytes. ^n1\n";
    let live_fp = anchor_fp(live_raw, "n1");

    std::fs::write(
        other.join("MERIDIAN.md"),
        "---\ntype: meridian-root\nversion: 1\nname: other\n---\n# Other\n",
    )
    .unwrap();
    std::fs::write(
        other.join("meridian/domain.md"),
        "---\nversion: 2\nsecondary:\n  - \"old/\"\n---\n# Domain\n",
    )
    .unwrap();
    // Longer path outside `old/` vs shorter path inside `old/`: without
    // `secondary: ["old/"]`, `old/a1b2c3d4.md` wins by path length and drifts!
    std::fs::write(other.join("active/nested/a1b2c3d4/a1b2c3d4.md"), live_raw).unwrap();
    std::fs::write(other.join("old/a1b2c3d4.md"), old_raw).unwrap();
    git_ok(&other, &["init", "-q"]);
    git_ok(&other, &["config", "user.email", "t@example.invalid"]);
    git_ok(&other, &["config", "user.name", "t"]);
    git_ok(&other, &["add", "-A"]);
    git_ok(&other, &["commit", "-q", "-m", "seed other"]);
    let live_oid = git_blob_oid(&other, "active/nested/a1b2c3d4/a1b2c3d4.md");

    let config = home.join("MERIDIAN.md");
    std::fs::write(
        &config,
        format!(
            "---\ntype: meridian-config\nversion: 1\n---\n# Config\n\n\
             ```meridian-mount\nname: other\npath: {}\nvault: other\n```\n",
            other.display()
        ),
    )
    .unwrap();

    std::fs::write(
        ws.join("holder.md"),
        format!(
            "# Holder\n\n{}",
            pin_block("other:a1b2c3d4", &live_oid, "n1", &live_fp)
        ),
    )
    .unwrap();
    git_ok(&ws, &["init", "-q"]);
    git_ok(&ws, &["config", "user.email", "t@example.invalid"]);
    git_ok(&ws, &["config", "user.name", "t"]);
    git_ok(&ws, &["add", "-A"]);
    git_ok(&ws, &["commit", "-q", "-m", "seed ws"]);

    // Bounded scoped `mrd check -- holder.md` must honor `other`'s `secondary: ["old/"]`
    // and exit 0 (green), matching `mrd walk`.
    let out = run_mrd(&ws, &config, &home, &["check", "--", "holder.md"]);
    assert!(
        out.status.success(),
        "bounded mrd check must honor mounted root secondary: prefixes.\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn mrd_links_in_process_honors_mdfs_config_yaml_secondary_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join("live/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(ws.join("past/a1/a1b2c3d4")).unwrap();

    let config = home.join("MERIDIAN.md");
    std::fs::write(&config, "---\ntype: meridian-config\nversion: 1\n---\n").unwrap();

    std::fs::write(ws.join("live/a1b2c3d4/a1b2c3d4.md"), "# Live\n").unwrap();
    std::fs::write(ws.join("past/a1/a1b2c3d4/a1b2c3d4.md"), "# Older\n").unwrap();
    std::fs::write(ws.join("past/a1/a1b2c3d4/note.md"), "See [[a1b2c3d4]].\n").unwrap();
    std::fs::write(
        ws.join("mdfs_config.yaml"),
        "version: 2\nignore: []\nsecondary:\n  - \"past/\"\n",
    )
    .unwrap();
    git_ok(&ws, &["init", "-q"]);

    let out = run_mrd(
        &ws,
        &config,
        &home,
        &["links", "--json", "past/a1/a1b2c3d4/note.md"],
    );
    assert!(
        out.status.success(),
        "mrd links failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(body["source"], "ephemeral", "must run in-process: {body}");
    assert!(
        body["links"]["files"]["past/a1/a1b2c3d4/note.md"]["resolved"]["live/a1b2c3d4/a1b2c3d4.md"]
            .is_number(),
        "in-process mrd links must honor mdfs_config.yaml secondary: prefixes: {body}"
    );
}

/// PR #767 R1 P1 #4 (`walk.rs:111-116`, `check_cmd.rs:2190,2291`): when
/// `meridian/domain.md` is staged with `secondary: ["past/"]` while the
/// unstaged worktree clears `secondary:`, `mrd check --staged` must evaluate
/// staged pins under the STAGED `meridian/domain.md` (green, exit 0), not the
/// unstaged worktree's `domain.secondary_prefixes()`.
#[test]
fn pr767_r1_p1_4_mrd_check_staged_uses_staged_domain_not_worktree_domain() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join("live/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(ws.join("past/a1/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(ws.join("meridian")).unwrap();

    let config = home.join("MERIDIAN.md");
    std::fs::write(&config, "---\ntype: meridian-config\nversion: 1\n---\n").unwrap();

    let live_raw = "# Live\n\nActive state. ^n1\n";
    let old_raw = "# Older\n\nStale state. ^n1\n";
    std::fs::write(ws.join("live/a1b2c3d4/a1b2c3d4.md"), live_raw).unwrap();
    std::fs::write(ws.join("past/a1/a1b2c3d4/a1b2c3d4.md"), old_raw).unwrap();
    std::fs::write(
        ws.join("meridian/domain.md"),
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    )
    .unwrap();

    let live_fp = anchor_fp(live_raw, "n1");
    let live_oid = git_blob_oid(&ws, "live/a1b2c3d4/a1b2c3d4.md");
    std::fs::write(
        ws.join("past/a1/a1b2c3d4/note.md"),
        format!(
            "# Note\n\n{}",
            pin_block("a1b2c3d4", &live_oid, "n1", &live_fp)
        ),
    )
    .unwrap();

    git_ok(&ws, &["init", "-q"]);
    git_ok(&ws, &["config", "user.email", "t@example.invalid"]);
    git_ok(&ws, &["config", "user.name", "t"]);
    git_ok(&ws, &["add", "-A"]);
    git_ok(&ws, &["commit", "-q", "-m", "seed"]);

    // Modify `meridian/domain.md` ONLY in the worktree (unstaged) to drop `secondary:`.
    // The git index still has `secondary: ["past/"]`!
    std::fs::write(
        ws.join("meridian/domain.md"),
        "---\nversion: 2\n---\n# Domain\n",
    )
    .unwrap();

    // `--commit-gate` gates on the staged interval (green, exit 0) even though
    // the unstaged worktree dropped `secondary:` and is red.
    let gate = run_mrd(&ws, &config, &home, &["check", "--commit-gate"]);
    assert!(
        gate.status.success(),
        "mrd check --commit-gate must evaluate staged meridian/domain.md (secondary: [past/]), not unstaged worktree domain.\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&gate.stdout),
        String::from_utf8_lossy(&gate.stderr),
    );
    let out = run_mrd(&ws, &config, &home, &["check", "--staged"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (_, staged_part) = stdout
        .split_once("interval: staged")
        .unwrap_or_else(|| panic!("expected staged interval in output:\n{stdout}"));
    assert!(
        !staged_part.contains("red content-drifted"),
        "staged interval must be green under staged meridian/domain.md, got:\n{stdout}"
    );
}
