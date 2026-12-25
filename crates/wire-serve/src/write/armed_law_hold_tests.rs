//! Round 3 row 6 (`tasks/write-door-one-hold`): the armed law is resolved
//! before the write flock, so a rule armed (or a pinned rule page tampered
//! with) before the commit flock/hold must still judge the write rather than
//! letting the pre-flock snapshot admit it.

use std::collections::BTreeMap;

use policy::armed::Mode;
use wire::{Edit, EditShape, ErrorCode, HpathSeg, Path, PinSpec, PutAt, ReadSel, SecRef};

use super::{CreateArgs, SpliceArgs, before_commit_lock, create, splice};

const BLOCK_RULE_PATH: &str = "rules/block-tasks.md";
const BLOCK_RULE_PAGE: &str = "---\ntags: [type/rule, rules/check]\nid: block.tasks\n\
    paths:\n  - tasks/**\n---\n\n# block.tasks\n\n\
    ```starlark\ndef check_change(change):\n    refuse(message = \"blocked by newly armed law\", \
    passing = \"rules/block-tasks.md#pass\")\n```\n";

const PASS_RULE_PATH: &str = "rules/pass-tasks.md";
const PASS_RULE_PAGE: &str = "---\ntags: [type/rule, rules/check]\nid: pass.tasks\n\
    paths:\n  - tasks/**\n---\n\n# pass.tasks\n\n\
    ```starlark\ndef check_change(change):\n    pass\n```\n";

fn write_page(root: &fs::WorkspaceRoot, rel: &str, bytes: &str) {
    let full = root.0.join(rel);
    std::fs::create_dir_all(full.parent().expect("parent dir")).expect("mkdir");
    std::fs::write(full, bytes).expect("write page");
}

fn arm_rule(root: &fs::WorkspaceRoot, path: &str, bytes: &str, id: &str, mode: Mode) {
    write_page(root, path, bytes);
    let index = policy::RuleIndex::discover([policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: path,
        bytes,
    }]);
    let mut source = BTreeMap::new();
    source.insert(path.to_string(), bytes.to_string());
    let rendered = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse(id).expect("legal rule id"),
            mode,
            attested_rev: policy::page_rev(bytes),
        }],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm fixture")
    .render();
    let session = crate::armed_disk::ArmSession::open(root).expect("open ArmSession");
    session.commit(&rendered).expect("commit ArmSession");
}

fn splice_args(path: &str, text: &str) -> SpliceArgs {
    SpliceArgs {
        id: None,
        path: Path(path.into()),
        origin: crate::guard::Origin::InProcess,
        actor: Some("agent:tester".into()),
        now: None,
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: vec![Edit {
            target: SecRef::Hpath {
                hpath: vec![HpathSeg {
                    h: "Task".into(),
                    n: None,
                }],
            },
            if_node_rev: None,
            edit: EditShape::Put {
                at: PutAt::Content,
                text: text.into(),
            },
        }],
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::new(),
    }
}

/// R3 row 6 (`splice_commit_only_lock`): a blocking rule armed via `ArmSession`
/// between pre-lock armed-law resolution and `acquire_write_lock` must refuse
/// the splice and leave the target file untouched.
#[test]
fn splice_rechecks_rule_armed_before_commit_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let initial = "# Task\n\ninitial.\n";
    write_page(&root, "tasks/item.md", initial);

    let hook_root = root.clone();
    before_commit_lock(move || {
        arm_rule(
            &hook_root,
            BLOCK_RULE_PATH,
            BLOCK_RULE_PAGE,
            "block.tasks",
            Mode::Block,
        );
    });

    let err = splice(
        &root,
        None,
        &splice_args("tasks/item.md", "updated.\n"),
        &[],
        None,
    )
    .expect_err("blocking rule armed before commit lock must refuse splice");
    assert_eq!(
        err.code,
        ErrorCode::ConventionFault,
        "expected ConventionFault from newly armed blocking rule, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("tasks/item.md")).expect("read item"),
        initial,
        "refused splice must leave tasks/item.md untouched"
    );
}

/// R3 row 6 (`create_until`): a blocking rule armed via `ArmSession` between
/// pre-lock armed-law resolution and `acquire_write_lock` must refuse the
/// create and leave the target path absent.
#[test]
fn create_rechecks_rule_armed_before_commit_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::create_dir_all(root.0.join("tasks")).expect("mkdir tasks");

    let hook_root = root.clone();
    before_commit_lock(move || {
        arm_rule(
            &hook_root,
            BLOCK_RULE_PATH,
            BLOCK_RULE_PAGE,
            "block.tasks",
            Mode::Block,
        );
    });

    let args = CreateArgs {
        id: None,
        path: Path("tasks/new.md".into()),
        body: "# Task\n\nborn.\n".into(),
        actor: Some("agent:tester".into()),
        now: None,
        if_root: None,
        dry: false,
        fields: BTreeMap::new(),
        props: BTreeMap::new(),
    };
    let err = create(&root, None, &args, &[])
        .expect_err("blocking rule armed before commit lock must refuse create");
    assert_eq!(
        err.code,
        ErrorCode::ConventionFault,
        "expected ConventionFault from newly armed blocking rule, got {err:?}"
    );
    assert!(
        !root.0.join("tasks/new.md").exists(),
        "refused create must leave tasks/new.md absent"
    );
}

/// R3 row 6 (`splice_until` non-mw pin path): a blocking rule armed between
/// entry `resolve_at` and `acquire_write_lock` must refuse the pin splice and
/// leave the pinning page untouched.
#[test]
fn pin_splice_rechecks_rule_armed_before_commit_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let status = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(dir.path())
        .status()
        .expect("git init");
    assert!(status.success(), "git init failed");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let initial = "# Task\n\ninitial.\n";
    write_page(&root, "tasks/item.md", initial);
    write_page(&root, "refs/src.md", "# Source\n\nbody.\n");

    let hook_root = root.clone();
    before_commit_lock(move || {
        arm_rule(
            &hook_root,
            BLOCK_RULE_PATH,
            BLOCK_RULE_PAGE,
            "block.tasks",
            Mode::Block,
        );
    });

    let mut args = splice_args("tasks/item.md", "updated.\n");
    args.actor = None; // CLI bare pin door: proof optional, focuses test on armed-law recheck
    args.pin = Some(PinSpec {
        target: Path("refs/src.md".into()),
        selector: ReadSel::Hpath {
            hpath: vec![HpathSeg {
                h: "Source".into(),
                n: None,
            }],
        },
        vibe: None,
        fingerprint: None,
        sec_rev: None,
        retire: None,
    });

    let err = splice(&root, None, &args, &[], None)
        .expect_err("blocking rule armed before pin splice flock must refuse");
    assert_eq!(
        err.code,
        ErrorCode::ConventionFault,
        "expected ConventionFault from newly armed blocking rule on pin splice, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("tasks/item.md")).expect("read item"),
        initial,
        "refused pin splice must leave tasks/item.md untouched"
    );
}

/// R3 row 6 (pinned rule page tampered on disk on an already-armed workspace):
/// modifying an attested rule page between pre-lock resolution and commit lock
/// must trigger re-resolution and refuse as an unattested/binding fault.
#[test]
fn splice_rechecks_tampered_pinned_rule_page_before_commit_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let initial = "# Task\n\ninitial.\n";
    write_page(&root, "tasks/item.md", initial);
    arm_rule(
        &root,
        PASS_RULE_PATH,
        PASS_RULE_PAGE,
        "pass.tasks",
        Mode::Block,
    );

    let hook_root = root.clone();
    before_commit_lock(move || {
        write_page(
            &hook_root,
            PASS_RULE_PATH,
            &format!("{PASS_RULE_PAGE}\n<!-- tampered -->\n"),
        );
    });

    let err = splice(
        &root,
        None,
        &splice_args("tasks/item.md", "updated.\n"),
        &[],
        None,
    )
    .expect_err("tampered pinned rule page before commit lock must refuse splice");
    assert_eq!(
        err.code,
        ErrorCode::ArmedDrift,
        "expected ArmedDrift on tampered pinned rule page, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("tasks/item.md")).expect("read item"),
        initial,
        "refused splice must leave tasks/item.md untouched"
    );
}
