//! `replace_section` and a heading's own block id (wire-contract § A.3, "The
//! heading's own block id stays"): the `check_write` pre-flight and the splice
//! apply one rule, and the def check's emptiness test reads it the same way.
//!
//! - An own-line `^id` flush under the heading is the heading's address, not its
//!   content: a section left holding only that line is empty, so
//!   `required-before-terminal` refuses `body: ""` at a terminal status in both
//!   doors.
//! - A body echoing the heading and its id is admitted by both doors.
//! - The echo of the heading's ids is dropped in any order, subset or blank
//!   separation, so no write leaves an id twice in the file.

use std::collections::BTreeMap;

use wire::{CheckWriteEdit, ErrorCode, HpathSeg, PlanEdit, ResponseBody};
use wire_serve::write::{SpliceArgs, splice};

/// Unique kind (no `$UCC_HOME/defs` or parent-walk shadow).
const DEF: &str = "---\ntype: def\ndefines: anchorprobe\nversion: 1\n---\n\n# Properties\n\n```yaml\ntype:      {shape: line, required: true, default: anchorprobe}\nstatus:    {shape: line, required: true, suggest: [open], terminal: [done]}\nclosed_at: {shape: iso, stamp: close}\n```\n^properties\n\n# Sections\n\n## section: Answer\n```yaml\nrequired-before-terminal: true\n```\n";

/// Terminal record whose guarded section carries its heading's own id.
const REC_DONE: &str = "---\ntype: anchorprobe\nstatus: done\nclosed_at: 2026-07-24T12:00:00\n---\n\n# Answer\n^answer\n\nthe answer body\n";

/// Open record whose section heading carries two ids.
const REC_TWO: &str =
    "---\ntype: anchorprobe\nstatus: open\nclosed_at:\n---\n\n# Answer\n^a\n^b\n\nold body\n";

fn workspace(rec: &str) -> (tempfile::TempDir, fs::WorkspaceRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("defs")).expect("defs dir");
    std::fs::write(dir.path().join("defs/anchorprobe.md"), DEF).expect("def");
    std::fs::write(dir.path().join("rec.md"), rec).expect("record");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    (dir, root)
}

fn seg(h: &str) -> HpathSeg {
    HpathSeg {
        h: h.into(),
        n: None,
    }
}

fn read(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("rec.md")).expect("read")
}

fn answer_rev(root: &fs::WorkspaceRoot) -> String {
    let doc = fs::load(root, std::path::Path::new("rec.md")).expect("load");
    let at = model::Ref::Hpath(vec![model::HpathSeg {
        h: "Answer".into(),
        n: None,
    }]);
    model::resolve(&doc, &at).expect("resolves").node_rev.0
}

/// The `check_write` pre-flight of `replace_section(Answer, body)`.
fn pre_flight(root: &fs::WorkspaceRoot, body: &str) -> Option<wire::CheckWriteRefuse> {
    let raw = std::fs::read_to_string(root.0.join("rec.md")).expect("read prev");
    let prev = wire_serve::check_write::build_doc(&raw);
    match wire_serve::check_write::check_write(
        &prev,
        &root.0.join("rec.md").display().to_string(),
        "w1234567",
        "2026-07-25T09:00:00Z",
        &[edit(body)],
    ) {
        ResponseBody::CheckWrite { refuse, .. } => refuse,
        other => panic!("check_write answers a CheckWrite body: {other:?}"),
    }
}

fn edit(body: &str) -> CheckWriteEdit {
    CheckWriteEdit {
        op: "replace_section".into(),
        at: vec![seg("Answer")],
        find: String::new(),
        body: body.into(),
        rev: "rev".into(),
        all: false,
    }
}

/// The splice of `replace_section(Answer, body)` at the section's live rev.
fn apply(root: &fs::WorkspaceRoot, body: &str) -> Result<(), Box<wire::ErrorBody>> {
    splice(
        root,
        None,
        &SpliceArgs {
            premises: Vec::new(),
            id: None,
            origin: wire_serve::guard::Origin::InProcess,
            path: wire::Path("rec.md".into()),
            actor: Some("w1234567".into()),
            now: Some("2026-07-25T09:00:00Z".into()),
            receipt: None,
            if_root: None,
            dry: false,
            force: false,
            edits: Vec::new(),
            plan_edits: vec![PlanEdit::ReplaceSection {
                hpath: vec![seg("Answer")],
                body: body.into(),
                rev: Some(answer_rev(root)),
            }],
            pin: None,
            fields: BTreeMap::default(),
        },
        &[],
        None,
    )
    .map(|_| ())
}

/// Each id keys the `# Answer` heading, once.
#[track_caller]
fn assert_ids_key_heading(doc: &model::Document, ids: &[&str], case: &str) {
    let heading = doc.raw.find("# Answer").expect("heading");
    for id in ids {
        let host = model::resolve(doc, &model::Ref::Anchor((*id).into()))
            .unwrap_or_else(|e| panic!("{case}: ^{id} resolves once: {e:?}"));
        assert_eq!(host.span.start, heading, "{case}: ^{id} keys # Answer");
    }
}

/// Finding R1-1 and R1-2 (`body: ""`): the section left holding only its
/// heading's id is empty at a terminal status, and both doors refuse.
#[test]
fn empty_body_on_anchored_required_section_refuses_in_both_doors() {
    let (dir, root) = workspace(REC_DONE);

    let refused = pre_flight(&root, "").expect("check_write refuses");
    assert_eq!(refused.class, "verdict", "a ladder refusal: {refused:?}");
    assert!(
        refused
            .message
            .contains("# Answer: must be non-empty before a terminal status"),
        "{refused:?}"
    );

    let err = apply(&root, "").expect_err("splice refuses an Answer left holding only ^answer");
    assert_eq!(err.code, ErrorCode::BadRequest, "{:?}", err.message);
    assert!(
        err.message
            .as_deref()
            .unwrap_or_default()
            .contains("# Answer: must be non-empty before a terminal status"),
        "{:?}",
        err.message
    );
    assert_eq!(read(&dir), REC_DONE, "nothing lands");
}

/// Finding R1-2 (heading and anchor echo): both doors admit a body that echoes
/// the heading and its id the way a read serves them.
#[test]
fn heading_and_anchor_echo_admitted_in_both_doors() {
    let body = "# Answer\n^answer\n\n- item\n";
    let (dir, root) = workspace(REC_DONE);

    assert_eq!(pre_flight(&root, body), None, "check_write admits the echo");
    let raw = std::fs::read_to_string(root.0.join("rec.md")).expect("read prev");
    let cand = wire_serve::check_write::candidate(
        &wire_serve::check_write::build_doc(&raw),
        &[edit(body)],
    )
    .expect("rebuilds");
    assert_eq!(cand.raw.matches("# Answer").count(), 1, "{:?}", cand.raw);
    assert_ids_key_heading(&cand, &["answer"], "candidate");

    apply(&root, body).expect("splice admits the echo");
    assert_eq!(
        read(&dir),
        "---\ntype: anchorprobe\nstatus: done\nclosed_at: 2026-07-24T12:00:00\n---\n\n# Answer\n^answer\n\n- item\n"
    );
}

/// Finding R1-3 (and R1-2, the same rule in the pre-flight): with two ids on the
/// heading, a subset, reordered or blank-separated echo is dropped and the ids
/// stay once each; an id the heading does not carry stays as body.
#[test]
fn heading_id_echo_in_any_order_leaves_each_id_once() {
    for (body, want) in [
        ("^b\n\nnew body\n", "# Answer\n^a\n^b\n\nnew body\n"),
        ("^b\n^a\n\nnew body\n", "# Answer\n^a\n^b\n\nnew body\n"),
        ("^a\n\n^b\n\nnew body\n", "# Answer\n^a\n^b\n\nnew body\n"),
        (
            "^other\n^a\nnew body\n",
            "# Answer\n^a\n^b\n\n^other\nnew body\n",
        ),
    ] {
        let (dir, root) = workspace(REC_TWO);
        let raw = std::fs::read_to_string(root.0.join("rec.md")).expect("read prev");
        let cand = wire_serve::check_write::candidate(
            &wire_serve::check_write::build_doc(&raw),
            &[edit(body)],
        )
        .unwrap_or_else(|e| panic!("{body:?}: rebuilds: {e:?}"));
        assert_ids_key_heading(&cand, &["a", "b"], &format!("candidate {body:?}"));
        assert_eq!(
            pre_flight(&root, body),
            None,
            "{body:?}: check_write admits"
        );

        apply(&root, body).unwrap_or_else(|e| panic!("{body:?}: splice admits: {e:?}"));
        let after = read(&dir);
        assert_eq!(
            after,
            format!("---\ntype: anchorprobe\nstatus: open\nclosed_at:\n---\n\n{want}"),
            "{body:?}"
        );
        assert_ids_key_heading(
            &wire_serve::check_write::build_doc(&after),
            &["a", "b"],
            &format!("splice {body:?}"),
        );
    }
}

/// One door's answer to `replace_section(path, body)` on `rec`: the file's
/// bytes after the edit, or the refusal's teaching.
type Door = Result<String, String>;

/// The `check_write` candidate's bytes, or its rebuild refusal.
fn candidate_door(rec: &str, path: &[&str], body: &str) -> Door {
    let prev = wire_serve::check_write::build_doc(rec);
    wire_serve::check_write::candidate(
        &prev,
        &[CheckWriteEdit {
            op: "replace_section".into(),
            at: path.iter().map(|h| seg(h)).collect(),
            find: String::new(),
            body: body.into(),
            rev: "rev".into(),
            all: false,
        }],
    )
    .map(|d| d.raw.to_string())
    .map_err(|e| format!("{}: {}", e.code, e.message))
}

/// The splice's committed bytes, or its refusal.
fn splice_door(rec: &str, path: &[&str], body: &str) -> Door {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("page.md"), rec).expect("seed");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let doc = fs::load(&root, std::path::Path::new("page.md")).expect("load");
    let at = model::Ref::Hpath(
        path.iter()
            .map(|h| model::HpathSeg {
                h: (*h).into(),
                n: None,
            })
            .collect(),
    );
    let rev = model::resolve(&doc, &at).expect("resolves").node_rev.0;
    splice(
        &root,
        None,
        &SpliceArgs {
            premises: Vec::new(),
            id: None,
            origin: wire_serve::guard::Origin::InProcess,
            path: wire::Path("page.md".into()),
            actor: Some("w1234567".into()),
            now: Some("2026-07-25T09:00:00Z".into()),
            receipt: None,
            if_root: None,
            dry: false,
            force: false,
            edits: Vec::new(),
            plan_edits: vec![PlanEdit::ReplaceSection {
                hpath: path.iter().map(|h| seg(h)).collect(),
                body: body.into(),
                rev: Some(rev),
            }],
            pin: None,
            fields: BTreeMap::default(),
        },
        &[],
        None,
    )
    .map(|_| std::fs::read_to_string(dir.path().join("page.md")).expect("read"))
    .map_err(|e| e.message.unwrap_or_default())
}

/// Review R2: the `check_write` candidate and the splice lower one
/// `replace_section` the same way — the candidate's bytes are the bytes the
/// splice commits, and a payload that escapes refuses in both with the same
/// teaching.
#[test]
fn check_write_candidate_and_splice_commit_the_same_bytes() {
    const ANCHORED: &str = "# Top\n\n## Answer\n^answer\n\nold\n\n## Next\n\nn\n";
    const PLAIN: &str = "# Top\n\n## Answer\n\nold\n\n## Next\n\nn\n";
    const AT_EOF: &str = "# Top\n\n## Answer";
    const TWO_IDS: &str = "# Top\n\n## Answer\n^a\n^b\n\nold\n";
    let path = ["Top", "Answer"];
    let mut disagree = Vec::new();
    for (rec, body) in [
        // R2 P1-a: the first content line keeps its indentation.
        (ANCHORED, "    ```yaml\n    k: v\n"),
        (ANCHORED, "    # Answer\n"),
        (ANCHORED, "  - sub-item\n"),
        // R2 P1-b (i): a heading echo indented 1 to 3 spaces is an echo.
        (ANCHORED, " ## Answer\n^answer\n\nnew body\n"),
        // R1: the heading's id kept, its echo dropped.
        (ANCHORED, "## Answer\n^answer\n\n- item\n"),
        (ANCHORED, ""),
        (TWO_IDS, "^b\n^a\n\nnew\n"),
        (TWO_IDS, "^a\n\n^b\n\nnew\n"),
        (TWO_IDS, "^other\n^a\nnew\n"),
        // R2 P1-b (ii): the echo compares the raw heading text.
        (PLAIN, "## Answer ^fake\n\nnew\n"),
        // R2 P2-a: the blank line under the heading.
        (PLAIN, "^foo\n"),
        (PLAIN, "## Answer\n\nnew\n"),
        (PLAIN, "### Sub\n\nx\n"),
        (PLAIN, "# Other\n\nx\n"),
        // R2 P3: an unterminated heading line at end of file.
        (AT_EOF, "new\n"),
        (AT_EOF, ""),
    ] {
        let cand = candidate_door(rec, &path, body);
        let spliced = splice_door(rec, &path, body);
        let same = match (&cand, &spliced) {
            (Ok(c), Ok(s)) => c == s,
            (Err(c), Err(s)) => {
                c.strip_prefix("E_PAYLOAD_ESCAPES_SECTION: ") == Some(s.as_str())
            }
            _ => false,
        };
        if !same {
            disagree.push(format!(
                "rec {rec:?} body {body:?}\n candidate: {cand:?}\n splice:    {spliced:?}"
            ));
        }
    }
    assert!(
        disagree.is_empty(),
        "the doors disagree on {} case(s):\n{}",
        disagree.len(),
        disagree.join("\n")
    );
}
