//! Row 7 (round 5 write-door review): a pin's anchor promotion must land inside
//! the same commit seam as the pinning page, middleware members/births, and
//! receipt — never committed to disk or overlaid into the resident memo ahead
//! of later fallible steps. A refused pin leaves both disk and memo unchanged
//! with no orphan `.tmp` files.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use policy::armed::Mode;
use wire::{ErrorCode, Path as WPath, PinSpec, ReceiptAddr, ResponseBody, Root};
use wire_serve::write::{ResidentDoor, SpliceArgs, WriteCache, splice};

const PINNER: &str = "---\ntitle: Plan\n---\n\n# Plan\n\ndraws from the spec.\n";
const TARGET: &str = "---\nstatus: draft\n---\n\n# Spec\n\n## Rule\n\nreview before closing.\n";

fn write_page(root: &fs::WorkspaceRoot, rel: &str, bytes: &str) {
    let full = root.0.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(full, bytes).expect("write page");
}

fn git_init(dir: &std::path::Path) {
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "pin-atom@example.invalid"],
        vec!["config", "user.name", "pin-atom"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .status()
            .expect("git runs in the test environment");
        assert!(status.success(), "git {args:?}");
    }
}

fn workspace() -> (tempfile::TempDir, fs::WorkspaceRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    write_page(&root, "plan.md", PINNER);
    write_page(&root, "spec.md", TARGET);
    git_init(dir.path());
    (dir, root)
}

fn arm_mw(root: &fs::WorkspaceRoot, id: &str, path_glob: &str, starlark: &str) {
    let page = format!(
        "---\ntags: [type/rule, rules/middleware]\nid: {id}\npaths:\n  - {path_glob}\n---\n\n\
         # {id}\n\n```starlark\n{starlark}```\n"
    );
    let rel = format!("rules/{id}.md");
    write_page(root, &rel, &page);
    let pages = [(rel.as_str(), page.as_str(), id, Mode::Block)];
    let index = policy::RuleIndex::discover(pages.iter().map(|(p, bytes, ..)| policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: p,
        bytes,
    }));
    let source: BTreeMap<String, String> = pages
        .iter()
        .map(|(p, bytes, ..)| ((*p).to_string(), (*bytes).to_string()))
        .collect();
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        pages
            .iter()
            .map(|(_, bytes, rid, mode)| policy::armed::ArmRequest {
                id: policy::RuleId::parse(rid).expect("legal id"),
                mode: *mode,
                attested_rev: policy::page_rev(bytes),
            }),
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm middleware")
    .render();
    write_page(root, fs::domain::ARMED_RULES_PATH, &artifact);
    write_page(root, fs::domain::ATTESTED_MARKER_PATH, "");
}

fn seed_cache(root: &fs::WorkspaceRoot) -> (WriteCache, Root) {
    let cache = Arc::new(Mutex::new(fs::DomainCache::new()));
    let head = {
        let mut memo = cache.lock().expect("lock");
        Root(memo.root(root).expect("seed root").0)
    };
    (cache, head)
}

fn proof_read(root: &fs::WorkspaceRoot, rel: &str, selector: &str) -> String {
    let doc = fs::load(root, std::path::Path::new(rel)).expect("load");
    let params = wire_serve::read::ReadParams {
        sections: Some(vec![wire::ReadSel::parse(selector)]),
        ..Default::default()
    };
    let body = wire_serve::read::composed_read(
        &doc,
        &WPath(rel.into()),
        &Root("r0".into()),
        &params,
        &wire_serve::read::NO_DECORATIONS,
    )
    .expect("read serves");
    let ResponseBody::Read { sections, .. } = body else {
        panic!("read body");
    };
    sections.expect("sections mode")[0]
        .fingerprint
        .clone()
        .expect("proof token")
}

fn pin_args(pinner: &str, target: &str, selector: &str, proof: &str) -> SpliceArgs {
    SpliceArgs {
        premises: Vec::new(),
        id: None,
        origin: wire_serve::guard::Origin::InProcess,
        path: WPath(pinner.into()),
        actor: Some("agent:pin-atom".into()),
        now: Some("2026-12-25T16:25:00Z".into()),
        receipt: None,
        if_root: None,
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(PinSpec {
            target: WPath(target.into()),
            selector: wire::ReadSel::parse(selector),
            vibe: None,
            fingerprint: Some(proof.to_owned()),
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::default(),
    }
}

fn rev(bytes: &str) -> String {
    model::build(bytes.to_string(), syntax::parse(bytes))
        .root
        .node_rev
        .0
}

fn assert_no_tmp_litter(dir: &std::path::Path) {
    fn walk(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                walk(&p, found);
            } else if p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".tmp"))
            {
                found.push(p);
            }
        }
    }
    let mut litter = Vec::new();
    walk(dir, &mut litter);
    assert!(
        litter.is_empty(),
        "orphan temp files left behind: {litter:?}"
    );
}

/// Refusal in `commit_set` (receipt path colliding with a middleware birth)
/// must leave both the promoted target page on disk and the shared resident
/// memo byte-unchanged.
#[test]
fn refused_promoting_pin_in_commit_set_leaves_target_and_memo_unchanged() {
    let (dir, root) = workspace();
    arm_mw(
        &root,
        "001-mw-birth",
        "plan.md",
        "def middleware(ctx):\n    create(path = \"born.md\", body = \"---\\nkind: born\\n---\\n# Born\\n\")\n",
    );
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let mut args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("born.md".into()),
        anchor: "r-pin".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &args, &[], Some(door))
        .expect_err("receipt colliding with middleware birth must refuse");
    assert_eq!(err.code, ErrorCode::IoError, "{err:?}");

    assert_eq!(
        std::fs::read_to_string(dir.path().join("spec.md")).expect("spec"),
        TARGET,
        "refused pin must leave target byte-unchanged on disk"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("plan.md")).expect("plan"),
        PINNER,
        "refused pin must leave pinning page byte-unchanged on disk"
    );
    assert!(
        !dir.path().join("born.md").exists(),
        "refused pin must not birth middleware target"
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    assert_eq!(
        memo_after, root_before,
        "refused pin must not advance resident memo without a Delta"
    );
    assert_no_tmp_litter(dir.path());
}

/// Self-pin refused in `commit_set` must leave the page byte-unchanged (no
/// half-landed `^plan` promotion marker) and resident memo intact.
#[test]
fn refused_self_pin_in_commit_set_leaves_page_and_memo_unchanged() {
    let (dir, root) = workspace();
    arm_mw(
        &root,
        "002-mw-birth",
        "plan.md",
        "def middleware(ctx):\n    create(path = \"born.md\", body = \"---\\nkind: born\\n---\\n# Born\\n\")\n",
    );
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "plan.md", "Plan");
    let mut args = pin_args("plan.md", "plan.md", "Plan", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("born.md".into()),
        anchor: "r-pin".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &args, &[], Some(door))
        .expect_err("receipt colliding with middleware birth must refuse self-pin");
    assert_eq!(err.code, ErrorCode::IoError, "{err:?}");

    assert_eq!(
        std::fs::read_to_string(dir.path().join("plan.md")).expect("plan"),
        PINNER,
        "refused self-pin must leave page byte-unchanged (no orphan promotion marker)"
    );
    assert!(
        !dir.path().join("born.md").exists(),
        "refused self-pin must not birth middleware target"
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    assert_eq!(
        memo_after, root_before,
        "refused self-pin must not advance resident memo without a Delta"
    );
    assert_no_tmp_litter(dir.path());
}

/// Single-file `commit_batch` path: a receipt refusal (`receipt_path ==
/// content_path`) must not have already renamed or overlaid the promoted target.
#[test]
fn refused_promoting_pin_on_same_file_receipt_leaves_target_and_memo_unchanged() {
    let (dir, root) = workspace();
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let mut args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("plan.md".into()),
        anchor: "r-pin".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &args, &[], Some(door))
        .expect_err("receipt_path == content_path must refuse");
    assert_eq!(err.code, ErrorCode::IoError, "{err:?}");

    assert_eq!(
        std::fs::read_to_string(dir.path().join("spec.md")).expect("spec"),
        TARGET,
        "refused pin must leave target byte-unchanged on disk"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("plan.md")).expect("plan"),
        PINNER,
        "refused pin must leave pinning page byte-unchanged on disk"
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    assert_eq!(
        memo_after, root_before,
        "refused pin must not advance resident memo without a Delta"
    );
    assert_no_tmp_litter(dir.path());
}

/// Refusal in `receipt_input` (receipt parent is a regular file, failing
/// `create_dir_all`) must leave the promoted target and resident memo untouched.
#[test]
fn refused_promoting_pin_on_receipt_input_io_error_leaves_target_and_memo_unchanged() {
    let (dir, root) = workspace();
    write_page(&root, "blocker", "not a directory\n");
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let mut args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("blocker/r.md".into()),
        anchor: "r-pin".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &args, &[], Some(door))
        .expect_err("uncreatable receipt dir must refuse");
    assert_eq!(err.code, ErrorCode::IoError, "{err:?}");

    assert_eq!(
        std::fs::read_to_string(dir.path().join("spec.md")).expect("spec"),
        TARGET,
        "refused pin must leave target byte-unchanged on disk"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("plan.md")).expect("plan"),
        PINNER,
        "refused pin must leave pinning page byte-unchanged on disk"
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    assert_eq!(
        memo_after, root_before,
        "refused pin must not advance resident memo without a Delta"
    );
    assert_no_tmp_litter(dir.path());
}

/// Positive parity: a promoting pin whose armed middleware also edits the
/// promoted target commits both changes atomically, agrees with disk snapshot,
/// and reports pre-promotion `file_rev_before` in the Delta.
#[test]
fn promoting_pin_with_middleware_editing_target_reports_pre_promotion_delta() {
    let (dir, root) = workspace();
    arm_mw(
        &root,
        "003-mw-edit-target",
        "plan.md",
        "def middleware(ctx):\n    set_field(path = \"spec.md\", key = \"status\", value = \"pinned\")\n",
    );
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let outcome = splice(&root, None, &args, &[], Some(door)).expect("pin + mw edit commits");
    let frame = outcome.committed.expect("committed frame");
    assert_eq!(frame.delta.root_before, root_before);

    let spec_after = std::fs::read_to_string(dir.path().join("spec.md")).expect("spec");
    assert!(
        spec_after.contains("^rule"),
        "anchor promoted: {spec_after}"
    );
    assert!(
        spec_after.contains("status: pinned"),
        "middleware edit landed: {spec_after}"
    );

    let spec_rows: Vec<_> = frame
        .delta
        .files
        .iter()
        .filter(|f| f.path.0 == "spec.md")
        .collect();
    assert_eq!(
        spec_rows.len(),
        1,
        "one changed file is one delta row: {:?}",
        frame.delta.files
    );
    assert_eq!(
        spec_rows[0].file_rev_before.as_ref().map(|r| r.0.as_str()),
        Some(rev(TARGET).as_str()),
        "before tense must be pre-promotion TARGET, not post-promotion bytes"
    );
    assert_eq!(
        spec_rows[0].file_rev_after.as_ref().map(|r| r.0.as_str()),
        Some(rev(&spec_after).as_str()),
    );

    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    let (_, disk_root) = fs::domain_snapshot(&root).expect("snapshot");
    assert_eq!(frame.delta.root_after, memo_after);
    assert_eq!(memo_after.0, disk_root.0);
    assert_no_tmp_litter(dir.path());
}

/// Positive parity: when a promoting pin's target is also the receipt file,
/// both the promoted anchor and the receipt line land in one atomic rename
/// with pre-promotion `file_rev_before` in the Delta and memo matching disk.
#[test]
fn promoting_pin_targeting_receipt_file_commits_atomically() {
    let (dir, root) = workspace();
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let mut args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("spec.md".into()),
        anchor: "r-pin".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let outcome = splice(&root, None, &args, &[], Some(door)).expect("pin + receipt on target");
    let frame = outcome.committed.expect("committed frame");
    assert_eq!(frame.delta.root_before, root_before);

    let spec_after = std::fs::read_to_string(dir.path().join("spec.md")).expect("spec");
    assert!(
        spec_after.contains("^rule"),
        "anchor promoted: {spec_after}"
    );
    assert!(
        spec_after.contains("^r-pin"),
        "receipt appended: {spec_after}"
    );
    let spec_rows: Vec<_> = frame
        .delta
        .files
        .iter()
        .filter(|f| f.path.0 == "spec.md")
        .collect();
    assert_eq!(spec_rows.len(), 1, "one file -> one delta row");
    assert_eq!(
        spec_rows[0].file_rev_before.as_ref().map(|r| r.0.as_str()),
        Some(rev(TARGET).as_str()),
    );
    assert_eq!(
        spec_rows[0].file_rev_after.as_ref().map(|r| r.0.as_str()),
        Some(rev(&spec_after).as_str()),
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    let (_, disk_root) = fs::domain_snapshot(&root).expect("snapshot");
    assert_eq!(frame.delta.root_after, memo_after);
    assert_eq!(memo_after.0, disk_root.0);
    assert_no_tmp_litter(dir.path());
}

/// Older P2 (PR #625 review, `write.rs:869`): when a promoting pin targets the
/// same file as `args.receipt` and the caller's receipt anchor equals the
/// auto-slugged anchor `mint_pin` just minted (`^rule`), preflight must refuse
/// BEFORE committing — leaving both files and the resident memo unchanged
/// instead of committing duplicate anchors and failing post-commit in
/// `resolve_receipt_fact`.
#[test]
fn promoting_pin_targeting_receipt_colliding_with_minted_anchor_refuses_before_commit() {
    let (dir, root) = workspace();
    let (cache, root_before) = seed_cache(&root);
    let proof = proof_read(&root, "spec.md", "Spec/Rule");
    let mut args = pin_args("plan.md", "spec.md", "Spec/Rule", &proof);
    args.receipt = Some(ReceiptAddr {
        path: WPath("spec.md".into()),
        anchor: "rule".into(),
    });

    let observe = || cache.lock().expect("lock").overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &args, &[], Some(door))
        .expect_err("colliding receipt anchor must refuse pre-commit");
    assert_eq!(err.code, ErrorCode::BadRequest, "{err:?}");
    assert_eq!(
        err.path,
        Some(WPath("spec.md".into())),
        "preflight refusal must name the receipt path: {err:?}"
    );
    assert!(
        err.message
            .as_deref()
            .is_some_and(|c| c.contains("already stands in spec.md")),
        "expected preflight collision refusal, not post-commit corruption: {err:?}"
    );

    assert_eq!(
        std::fs::read_to_string(dir.path().join("plan.md")).expect("plan"),
        PINNER,
        "pinning page must remain byte-unchanged on preflight refusal"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("spec.md")).expect("spec"),
        TARGET,
        "target/receipt page must remain byte-unchanged on preflight refusal"
    );
    let memo_after = Root(
        cache
            .lock()
            .expect("lock")
            .overlay_root()
            .expect("overlay")
            .0,
    );
    assert_eq!(
        memo_after, root_before,
        "resident memo must stay at root_before on preflight refusal"
    );
    assert_no_tmp_litter(dir.path());
}
