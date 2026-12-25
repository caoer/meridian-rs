//! A rule page this desk armed stays its own at the replication door
//! (wire-contract § A.14): its attestation names the bytes that stand here.

use wire::{ErrorCode, NodeRev, Path};
use wire_serve::write::{ReplicateArgs, replicate};

const PAGE: &str = "rules/frozen-guide.md";
const RULE: &str = "---\ntags: [type/rule, rules/check]\nid: frozen.guide\npaths:\n  - guide.md\n\
    ---\n\n# frozen guide\n\n```starlark\ndef check_change(change):\n    refuse(message = \"no\", \
    passing = \"leave it\")\n```\n";

fn arm(root: &fs::WorkspaceRoot) {
    let write = |rel: &str, body: &str| {
        let path = root.0.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, body).expect("write");
    };
    write(PAGE, RULE);
    let index = policy::RuleIndex::discover([policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: PAGE,
        bytes: RULE,
    }]);
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse("frozen.guide").expect("id"),
            mode: policy::armed::Mode::Block,
            attested_rev: policy::page_rev(RULE),
        }],
        &wire_serve::armed_disk::DiskPages::new(root),
        policy::CheckLimits::default(),
    )
    .expect("arm");
    write(fs::domain::ARMED_RULES_PATH, &artifact.render());
    write(fs::domain::ATTESTED_MARKER_PATH, "");
}

fn rev(body: &str) -> NodeRev {
    NodeRev(
        model::build(body.to_owned(), syntax::parse(body))
            .root
            .node_rev
            .0,
    )
}

fn args(path: &str, before: &str, body: &str) -> ReplicateArgs {
    ReplicateArgs {
        path: Path(path.into()),
        body: body.to_owned(),
        rev: rev(body),
        if_file_rev: Some(rev(before)),
        if_absent: false,
        actor: None,
        now: None,
    }
}

#[test]
fn an_armed_page_refuses_and_a_page_the_rule_governs_lands() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    arm(&root);
    std::fs::write(root.0.join("guide.md"), "# Guide\n").expect("seed");

    let moved = format!("{RULE}\nmore\n");
    let refused = replicate(&root, None, &args(PAGE, RULE, &moved), None, None)
        .expect_err("the armed page is this desk's own");
    assert_eq!(refused.code, ErrorCode::BindingBreak);
    assert_eq!(
        std::fs::read_to_string(root.0.join(PAGE)).expect("read"),
        RULE
    );

    // The rule refuses every change here; it judged this one on its own desk.
    let peer = "# Guide\n\nfrom the peer\n";
    replicate(
        &root,
        None,
        &args("guide.md", "# Guide\n", peer),
        None,
        None,
    )
    .expect("a peer's committed bytes meet no convention");
    assert_eq!(
        std::fs::read_to_string(root.0.join("guide.md")).expect("read"),
        peer
    );
}
