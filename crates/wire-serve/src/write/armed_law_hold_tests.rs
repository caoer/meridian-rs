//! Round 3 row 6 (`tasks/write-door-one-hold`): the armed law is resolved
//! before the write flock, so a rule armed (or a pinned rule page tampered
//! with) before the commit flock/hold must still judge the write rather than
//! letting the pre-flock snapshot admit it.

use std::collections::BTreeMap;

use policy::armed::Mode;
use wire::{Edit, EditShape, ErrorCode, HpathSeg, Path, PinSpec, PutAt, ReadSel, SecRef};

use super::{
    CreateArgs, SpliceArgs, before_commit_lock, before_validate_set_member, create, splice,
};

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

fn arm_rules(root: &fs::WorkspaceRoot, rules: &[(&str, &str, &str, Mode)]) {
    let mut source = BTreeMap::new();
    for (path, bytes, _, _) in rules {
        write_page(root, path, bytes);
        source.insert((*path).to_string(), (*bytes).to_string());
    }
    let index =
        policy::RuleIndex::discover(rules.iter().map(|(path, bytes, _, _)| policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: path,
            bytes,
        }));
    let rendered = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        rules
            .iter()
            .map(|(_, bytes, id, mode)| policy::armed::ArmRequest {
                id: policy::RuleId::parse(id).expect("legal rule id"),
                mode: *mode,
                attested_rev: policy::page_rev(bytes),
            }),
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm fixture")
    .render();
    let session = crate::armed_disk::ArmSession::open(root).expect("open ArmSession");
    session.commit(&rendered).expect("commit ArmSession");
}

/// PR #670 R1 P1 #1 (`splice_pin_commit_only_lock`): when a pin with armed
/// middleware promotes an anchor on a target page (`docs/target.md`), tampering
/// with a rule page that governs `docs/**` (and NOT the pinning page
/// `tasks/item.md`) between `plan_promotion` and commit lock must still be
/// caught under the commit lock so the promotion does not land unchecked.
#[test]
fn pin_mw_promotion_target_rechecks_tampered_rule_page_before_commit_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let status = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(dir.path())
        .status()
        .expect("git init");
    assert!(status.success(), "git init failed");

    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let initial_item = "---\nstatus: open\n---\n# Task\n\ninitial.\n";
    let initial_target = "# Spec\n\n## Alpha\n\nbody.\n";
    write_page(&root, "tasks/item.md", initial_item);
    write_page(&root, "docs/target.md", initial_target);

    let mw_path = "rules/000-tag-tasks.md";
    let mw_page = "---\ntags: [type/rule, rules/middleware]\nid: 000-tag-tasks\n\
        paths:\n  - tasks/**\n---\n\n# 000-tag-tasks\n\n\
        ```starlark\ndef middleware(ctx):\n    \
        set_field(path = ctx.after.path, key = \"mw\", value = \"yes\")\n```\n";
    let docs_rule_path = "docs/rules/pass-docs.md";
    let docs_rule_page = "---\ntags: [type/rule, rules/check]\nid: pass.docs\n\
        paths:\n  - docs/**\n---\n\n# pass.docs\n\n\
        ```starlark\ndef check_change(change):\n    pass\n```\n";

    write_page(&root, mw_path, mw_page);
    write_page(&root, docs_rule_path, docs_rule_page);
    let mut source = BTreeMap::new();
    source.insert(mw_path.to_string(), mw_page.to_string());
    source.insert(docs_rule_path.to_string(), docs_rule_page.to_string());
    let index = policy::RuleIndex::discover([
        policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: mw_path,
            bytes: mw_page,
        },
        policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: docs_rule_path,
            bytes: docs_rule_page,
        },
    ]);
    let mut artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse("000-tag-tasks").expect("legal rule id"),
            mode: Mode::Block,
            attested_rev: policy::page_rev(mw_page),
        }],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm mw fixture");
    let docs_root = policy::armed::ArmRoot::parse("docs").expect("docs arm root");
    let docs_artifact = policy::armed::arm(
        &index,
        &docs_root,
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse("pass.docs").expect("legal rule id"),
            mode: Mode::Block,
            attested_rev: policy::page_rev(docs_rule_page),
        }],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm docs fixture");
    artifact.merge(docs_artifact).expect("merge artifacts");
    let session = crate::armed_disk::ArmSession::open(&root).expect("open ArmSession");
    session
        .commit(&artifact.render())
        .expect("commit ArmSession");

    let hook_root = root.clone();
    before_commit_lock(move || {
        write_page(
            &hook_root,
            docs_rule_path,
            &format!("{docs_rule_page}\n<!-- tampered -->\n"),
        );
    });

    let mut args = splice_args("tasks/item.md", "updated.\n");
    args.actor = None; // bare pin door: proof optional, focuses on promotion armed-law recheck
    args.pin = Some(PinSpec {
        target: Path("docs/target.md".into()),
        selector: ReadSel::Hpath {
            hpath: vec![
                HpathSeg {
                    h: "Spec".into(),
                    n: None,
                },
                HpathSeg {
                    h: "Alpha".into(),
                    n: None,
                },
            ],
        },
        vibe: None,
        fingerprint: None,
        sec_rev: None,
        retire: None,
    });

    let err = splice(&root, None, &args, &[], None)
        .expect_err("tampered promotion-target rule page before commit lock must refuse pin+mw");
    assert_eq!(
        err.code,
        ErrorCode::ArmedDrift,
        "expected ArmedDrift on tampered promotion-target rule page, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("tasks/item.md")).expect("read item"),
        initial_item,
        "refused pin+mw splice must leave tasks/item.md untouched"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("docs/target.md")).expect("read target"),
        initial_target,
        "refused pin+mw splice must leave docs/target.md untouched"
    );
}

/// PR #670 R1 P1 #2 (`validate_set_member` split-snapshot ABA):
/// `member_snap` is captured before `validate_set_member`, so if `armed-rules`
/// briefly switches from blocking to passing before `validate_set_member` and
/// switches back to blocking before commit lock (ABA), `validate_set_member`
/// must judge strictly against `member_snap.law` and refuse.
#[test]
fn mw_set_member_uses_captured_snapshot_against_aba() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let initial_item = "---\nstatus: open\n---\n# Task\n\ninitial.\n";
    let initial_member = "---\nstatus: open\n---\n# Member\n";
    write_page(&root, "tasks/item.md", initial_item);
    write_page(&root, "members/m.md", initial_member);

    let mw_path = "rules/000-touch-member.md";
    let mw_page = "---\ntags: [type/rule, rules/middleware]\nid: 000-touch-member\n\
        paths:\n  - tasks/**\n---\n\n# 000-touch-member\n\n\
        ```starlark\ndef middleware(ctx):\n    \
        set_field(path = \"members/m.md\", key = \"touched\", value = \"yes\")\n```\n";
    let block_member_path = "rules/block-members.md";
    let block_member_page = "---\ntags: [type/rule, rules/check]\nid: block.members\n\
        paths:\n  - members/**\n---\n\n# block.members\n\n\
        ```starlark\ndef check_change(change):\n    refuse(message = \"blocked member\", \
        passing = \"rules/block-members.md#pass\")\n```\n";
    let pass_member_path = "rules/pass-members.md";
    let pass_member_page = "---\ntags: [type/rule, rules/check]\nid: pass.members\n\
        paths:\n  - members/**\n---\n\n# pass.members\n\n\
        ```starlark\ndef check_change(change):\n    pass\n```\n";

    arm_rules(
        &root,
        &[
            (mw_path, mw_page, "000-touch-member", Mode::Block),
            (
                block_member_path,
                block_member_page,
                "block.members",
                Mode::Block,
            ),
        ],
    );

    let switch_root = root.clone();
    before_validate_set_member(move || {
        arm_rules(
            &switch_root,
            &[
                (mw_path, mw_page, "000-touch-member", Mode::Block),
                (
                    pass_member_path,
                    pass_member_page,
                    "pass.members",
                    Mode::Block,
                ),
            ],
        );
    });

    let restore_root = root.clone();
    before_commit_lock(move || {
        arm_rules(
            &restore_root,
            &[
                (mw_path, mw_page, "000-touch-member", Mode::Block),
                (
                    block_member_path,
                    block_member_page,
                    "block.members",
                    Mode::Block,
                ),
            ],
        );
    });

    let err = splice(
        &root,
        None,
        &splice_args("tasks/item.md", "updated.\n"),
        &[],
        None,
    )
    .expect_err("split-snapshot ABA must not admit member write blocked by captured snapshot");
    assert_eq!(
        err.code,
        ErrorCode::ConventionFault,
        "expected ConventionFault from captured member_snap.law, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("members/m.md")).expect("read member"),
        initial_member,
        "refused splice must leave members/m.md untouched"
    );
}

/// PR #670 R1 P3 #1 (`DiskPages::read`): a cached error preserves the original
/// `ErrorKind` instead of synthesizing `NotFound` on repeat reads.
#[test]
fn disk_pages_preserves_error_kind_on_cached_repeat_read() {
    use policy::armed::PageSource;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::create_dir_all(root.0.join("rules/is-a-dir.md")).expect("mkdir");

    let pages = crate::armed_disk::DiskPages::new(&root);
    let first = pages
        .read("rules/is-a-dir.md")
        .expect_err("directory read must fail");
    assert_ne!(
        first.kind(),
        std::io::ErrorKind::NotFound,
        "first error on a directory must not be NotFound: {first:?}"
    );
    let second = pages
        .read("rules/is-a-dir.md")
        .expect_err("cached error must still fail");
    assert_eq!(
        second.kind(),
        first.kind(),
        "cached DiskPages::read error must preserve original ErrorKind"
    );
}

/// PR #670 R1 P3 #2 (`MAX_MW_RETRIES` exhaustion): when retries exhaust because
/// the armed law kept moving, the refusal names the armed law rather than
/// claiming a middleware auxiliary file or ctx.sql head moved.
#[test]
fn armed_law_retry_exhaustion_reports_armed_law_message() {
    fn install_rearm_hook(root: fs::WorkspaceRoot, remaining: usize) {
        if remaining == 0 {
            return;
        }
        before_commit_lock(move || {
            let page = format!(
                "---\ntags: [type/rule, rules/check]\nid: pass.tasks\n\
                 paths:\n  - tasks/**\n---\n\n# pass.tasks\n\n\
                 <!-- gen {remaining} -->\n\
                 ```starlark\ndef check_change(change):\n    pass\n```\n"
            );
            arm_rule(&root, PASS_RULE_PATH, &page, "pass.tasks", Mode::Block);
            install_rearm_hook(root, remaining - 1);
        });
    }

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

    install_rearm_hook(root.clone(), super::MAX_MW_RETRIES + 1);

    let err = splice(
        &root,
        None,
        &splice_args("tasks/item.md", "updated.\n"),
        &[],
        None,
    )
    .expect_err("exhausting retries on moving armed law must refuse");
    assert_eq!(err.code, ErrorCode::WriteConflict, "got {err:?}");
    assert_eq!(
        err.path,
        Some(Path(fs::domain::ARMED_RULES_PATH.to_owned())),
        "got {err:?}"
    );
    let msg = err.message.as_deref().unwrap_or("");
    assert!(
        msg.contains("armed law"),
        "expected armed-law exhaustion message, got: {msg}"
    );
    assert!(
        !msg.contains("middleware"),
        "armed-law exhaustion must not claim middleware drift, got: {msg}"
    );
}
