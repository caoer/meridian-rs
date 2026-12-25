//! The document target and the heading line (wire-contract § A.3): a replace
//! with no section, a replace that takes in its own heading, a create whose
//! body repeats its title, and a row appended to a table — each through the
//! pre-flight and the production splice, which must agree.

use std::collections::BTreeMap;
use std::path::PathBuf;

use wire::{CheckWriteEdit, ErrorBody, HpathSeg, Path as WPath, PlanEdit};
use wire_serve::write::{SpliceArgs, splice};

fn segs(path: &[&str]) -> Vec<HpathSeg> {
    path.iter()
        .map(|h| HpathSeg {
            h: (*h).into(),
            n: None,
        })
        .collect()
}

fn run(seed: &str, edit: PlanEdit) -> Result<String, Box<ErrorBody>> {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("page.md");
    std::fs::write(&file, seed).expect("seed");
    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        origin: wire_serve::guard::Origin::InProcess,
        path: WPath("page.md".into()),
        actor: Some("agent:t".into()),
        now: Some("2026-12-24T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: vec![edit],
        pin: None,
        fields: BTreeMap::default(),
    };
    let root = fs::WorkspaceRoot(PathBuf::from(dir.path()));
    splice(&root, None, &args, &[], None)?;
    Ok(std::fs::read_to_string(&file).expect("read back"))
}

/// The pre-flight's candidate for the same replace.
fn preflight(seed: &str, at: &[&str], find: &str, body: &str) -> Result<String, String> {
    let doc = wire_serve::check_write::build_doc(seed);
    wire_serve::check_write::candidate(
        &doc,
        &[CheckWriteEdit {
            op: "replace".into(),
            at: segs(at),
            find: find.into(),
            body: body.into(),
            rev: String::new(),
            all: false,
        }],
    )
    .map(|d| String::from(&*d.raw))
    .map_err(|e| e.message)
}

fn replace(at: &[&str], old: &str, new: &str, rev: Option<&str>) -> PlanEdit {
    PlanEdit::Match {
        hpath: segs(at),
        old: old.into(),
        new: new.into(),
        all: false,
        rev: rev.map(Into::into),
    }
}

/// Both doors on one replace; the bytes must be the same.
fn both(seed: &str, at: &[&str], old: &str, new: &str) -> String {
    let landed = run(seed, replace(at, old, new, None)).expect("splice commits");
    assert_eq!(preflight(seed, at, old, new).expect("pre-flight"), landed);
    landed
}

const PAGE: &str = "---\nstatus: OPEN\n---\nSTATE: OPEN\n\n# T\n\n## A\n\nx\n\n## B\n\ny\n";

#[test]
fn a_replace_with_no_section_reaches_text_above_the_first_heading() {
    let got = both(PAGE, &[], "STATE: OPEN", "STATE: DONE");
    assert_eq!(got, PAGE.replace("STATE: OPEN", "STATE: DONE"));
}

/// `OPEN` stands in the frontmatter too; the body's one is replaced.
#[test]
fn frontmatter_is_never_the_replaced_occurrence() {
    let got = both(PAGE, &[], "OPEN", "DONE");
    assert_eq!(got, PAGE.replace("STATE: OPEN", "STATE: DONE"));
    let err = run(PAGE, replace(&[], "status: OPEN", "status: x", None)).expect_err("refuses");
    assert!(err.message.unwrap().contains("properties"));
}

#[test]
fn a_document_replace_needs_one_occurrence() {
    let err = run("a\n\na\n", replace(&[], "a", "b", None)).expect_err("refuses");
    assert!(err.message.unwrap().contains("2 times"));
}

#[test]
fn a_document_with_no_headings_takes_replace_and_append() {
    assert_eq!(
        both("---\nk: v\n---\n\none\n", &[], "one", "two"),
        "---\nk: v\n---\n\ntwo\n"
    );
    let add = |body: &str| PlanEdit::Append {
        hpath: Vec::new(),
        body: body.into(),
        rev: None,
    };
    assert_eq!(run("one\n", add("two")).expect("commits"), "one\n\ntwo\n");
    let err = run(PAGE, add("two")).expect_err("the end belongs to B");
    assert!(err.message.unwrap().contains("last section"));
}

#[test]
fn a_replace_at_a_section_renames_its_own_heading() {
    assert_eq!(
        both(PAGE, &["T", "A"], "## A", "## A2"),
        PAGE.replace("## A", "## A2")
    );
    assert_eq!(
        both(PAGE, &["T"], "# T\n", "# Title\n"),
        PAGE.replace("# T\n", "# Title\n")
    );
}

/// Two sections read alike from the heading on: the addressed one is renamed.
#[test]
fn a_rename_lands_on_the_addressed_section() {
    let seed = "# T\n\n## P\n\n### S\n\nx\n\n## Q\n\n### S\n\nx\n";
    let got = both(seed, &["T", "Q", "S"], "### S", "### R");
    assert_eq!(got, "# T\n\n## P\n\n### S\n\nx\n\n## Q\n\n### R\n\nx\n");
}

/// Removing the heading, or lifting it over its children, still refuses.
#[test]
fn a_replace_that_unmakes_a_heading_with_children_refuses() {
    for new in ["T", "### T"] {
        let err = run(PAGE, replace(&[], "# T", new, None)).expect_err("refuses");
        assert_eq!(err.code, wire::ErrorCode::WouldCorrupt, "{new}");
    }
}

/// A parent's replace renames a child that has children of its own.
#[test]
fn a_parent_replace_renames_a_child_heading() {
    let seed = "# T\n\n## A\n\n### S\n\nx\n";
    assert_eq!(
        both(seed, &["T"], "## A", "## B"),
        seed.replace("## A", "## B")
    );
}

/// The heading's text in the content too: the content's is replaced.
#[test]
fn a_find_present_in_the_content_stays_in_the_content() {
    let got = both(
        "# T\n\n## Alpha\n\nAlpha\n",
        &["T", "Alpha"],
        "Alpha",
        "Beta",
    );
    assert_eq!(got, "# T\n\n## Alpha\n\nBeta\n");
}

#[test]
fn a_rename_holds_the_callers_rev_to_the_section() {
    let err = run(
        PAGE,
        replace(&["T", "A"], "## A", "## A2", Some("deadbeefdeadbeef")),
    )
    .expect_err("stale rev refuses");
    assert_eq!(err.code, wire::ErrorCode::CasMismatch);
    let doc = wire_serve::check_write::build_doc(PAGE);
    let own = model::resolve(
        &doc,
        &model::Ref::Hpath(vec![
            model::HpathSeg {
                h: "T".into(),
                n: None,
            },
            model::HpathSeg {
                h: "A".into(),
                n: None,
            },
        ]),
    )
    .expect("resolves");
    run(
        PAGE,
        replace(&["T", "A"], "## A", "## A2", Some(&own.node_rev.0)),
    )
    .expect("own rev commits");
}

#[test]
fn a_create_body_that_repeats_the_title_births_one_heading() {
    for body in ["## New\n\ntext", "# New\ntext", "text"] {
        let got = run(
            "# T\n\nx\n",
            PlanEdit::Create {
                parent_hpath: segs(&["T"]),
                title: "New".into(),
                body: body.into(),
                rev: None,
            },
        )
        .expect("commits");
        assert_eq!(got, "# T\n\nx\n\n## New\n\ntext\n");
    }
}

#[test]
fn a_row_appended_to_a_table_stays_in_it() {
    let seed = "# T\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
    let add = |body: &str| {
        run(
            seed,
            PlanEdit::Append {
                hpath: segs(&["T"]),
                body: body.into(),
                rev: None,
            },
        )
        .expect("commits")
    };
    assert_eq!(add("| 3 | 4 |"), format!("{seed}| 3 | 4 |\n"));
    assert_eq!(
        add("| c |\n|---|\n| 5 |"),
        format!("{seed}\n| c |\n|---|\n| 5 |\n")
    );
}
