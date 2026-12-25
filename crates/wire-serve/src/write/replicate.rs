//! The replication door (wire-contract § A.14): whole-file bytes a peer desk
//! committed, landed verbatim.
//!
//! The rules that judge a write ran on the desk that took it, and a rule that
//! changed bytes here would fork the record. So this door translates nothing
//! and runs neither middleware nor conventions, and it is the one door where
//! the `meridian-lock` bytes may differ from the pre-image without a pin of
//! this call: the peer's engine minted them.

use std::path::Path as FsPath;
use std::time::Instant;

use wire::{DeltaFrame, ErrorBody, ErrorCode, NodeRev, Path, ResponseBody, Root};

use super::{
    Guards, ResidentDoor, absent_rev, acquire_write_lock, assemble_delta, cas_mismatch, close_hold,
    commit_io_to_wire, door_cache, io_to_wire, machinery_contained, observed_root, occupant_rev,
    overlay_reserved, path_confined, read_live_bytes, settled_root,
};
use crate::{bad_request, load_doc};

/// One `replicate` request.
#[derive(Debug, Clone)]
pub struct ReplicateArgs {
    pub path: Path,
    /// The whole file, verbatim.
    pub body: String,
    /// The file rev the writing desk's engine answered for `body`.
    pub rev: NodeRev,
    /// The rev the writing desk's commit replaced; exactly one of this and
    /// `if_absent`.
    pub if_file_rev: Option<NodeRev>,
    pub if_absent: bool,
    pub actor: Option<String>,
    pub now: Option<String>,
}

/// What a replicated write landed.
#[derive(Debug)]
pub struct ReplicateOutcome {
    /// `None` on a birth.
    pub file_rev_before: Option<NodeRev>,
    pub file_rev_after: NodeRev,
    pub root_before: Root,
    pub root_after: Root,
    /// `None` when these bytes already stood here.
    pub committed: Option<DeltaFrame>,
}

/// Project a landed replication into its wire response body.
#[must_use]
pub fn replicate_response(path: Path, out: &ReplicateOutcome) -> ResponseBody {
    ResponseBody::Replicate {
        path,
        file_rev_before: out.file_rev_before.clone(),
        file_rev_after: out.file_rev_after.clone(),
        root_before: out.root_before.clone(),
        root_after: out.root_after.clone(),
        seq: out.committed.as_ref().map(|frame| frame.delta.seq),
    }
}

/// The temp file waiting for its rename.
enum Staged {
    Replace(fs::StagedReplace),
    /// `None`: the parent directory does not exist yet, and is made under the
    /// lock.
    Birth(Option<fs::StagedCreate>),
}

/// Land a peer desk's committed bytes at `args.path` (§ A.14).
///
/// Staging and its fsync run before the write flock. Under it, one memo hold
/// covers the comparison of the live bytes with the ones the premise was
/// judged on, the rename and the overlay.
///
/// # Errors
/// The refusals of § A.14; nothing was written in any of them.
pub fn replicate(
    root: &fs::WorkspaceRoot,
    seq: Option<&dyn crate::seq::SeqSink>,
    args: &ReplicateArgs,
    supplied: Option<ResidentDoor<'_>>,
    deadline: Option<Instant>,
) -> Result<ReplicateOutcome, Box<ErrorBody>> {
    path_confined(root, &args.path)?;
    machinery_contained(&args.path)?;
    no_symlink_in_path(root, &args.path)?;
    premise_present(args)?;

    let after_doc = model::candidate_of_body(&args.path.0, args.body.clone());
    let file_rev_after = NodeRev(after_doc.document().root.node_rev.0.clone());
    if file_rev_after != args.rev {
        return Err(bad_request(format!(
            "refused: `body` for {} hashes to {}, and `rev` says the writing desk committed {} — \
             the bytes were cut or changed on the way. Nothing was written. Fetch the file from \
             the writing desk again and resend it whole",
            args.path.0, file_rev_after.0, args.rev.0
        )));
    }
    refuse_armed_page(root, &args.path)?;

    let mut door = door_cache(root, supplied);
    door.deadline = deadline;
    let fs_path = FsPath::new(&args.path.0);
    let before = match &args.if_file_rev {
        Some(expected) => {
            let doc = load_doc(root, &args.path)?;
            let actual = NodeRev(doc.root.node_rev.0.clone());
            if actual != *expected {
                return Err(cas_mismatch(expected, &actual));
            }
            Some(doc)
        }
        None => None,
    };
    if let Some(doc) = &before
        && doc.raw.as_str() == args.body.as_str()
    {
        #[cfg(test)]
        super::run_before_commit_lock();

        let _flock = acquire_write_lock(root)?;
        no_symlink_in_path(root, &args.path)?;
        refuse_armed_page(root, &args.path)?;
        still_at_premise(root, &args.path, doc)?;
        let standing = observed_root(root, &door)?;
        return Ok(ReplicateOutcome {
            file_rev_before: args.if_file_rev.clone(),
            file_rev_after,
            root_before: standing.clone(),
            root_after: standing,
            committed: None,
        });
    }
    let staged = match &before {
        Some(doc) => Staged::Replace(
            fs::stage_replace(root, fs_path, doc.raw.as_bytes(), &after_doc)
                .map_err(|e| commit_io_to_wire(&e, &args.path))?,
        ),
        None => Staged::Birth(
            fs::stage_create_if_parent_exists(root, fs_path, &after_doc)
                .map_err(|e| io_to_wire(&e))?,
        ),
    };

    #[cfg(test)]
    super::run_before_commit_lock();

    let flock = acquire_write_lock(root)?;
    no_symlink_in_path(root, &args.path)?;
    refuse_armed_page(root, &args.path)?;
    let root_before = settled_root(root, seq, &door, [&args.path])?;
    let guards = Guards {
        if_root: None,
        premises: &[],
    };
    let mut memo = door.hold(root, guards, &[&args.path])?;
    if let Some(doc) = &before {
        still_at_premise(root, &args.path, doc)?;
    }
    commit_staged(root, fs_path, &args.path, staged, &after_doc)?;
    overlay_reserved(&mut memo, &[(&args.path.0, after_doc.raw())])?;
    let (root_after, publish) = close_hold(memo, seq)?;

    let files: Vec<wire::DeltaFile> =
        model::delta::file_delta(before.as_ref(), Some(after_doc.document()))
            .map(|fd| wire_map::project_file_delta(&args.path.0, &fd))
            .into_iter()
            .collect();
    let number = crate::seq::allocate(seq, &flock, &root_before, &root_after, &files);
    let mut committed = assemble_delta(
        number,
        root_before.clone(),
        root_after.clone(),
        args.actor.clone(),
        args.now.clone(),
        files,
    );
    committed.replicated = true;
    crate::seq::publish(publish, &flock, &committed);
    Ok(ReplicateOutcome {
        file_rev_before: before.map(|doc| NodeRev(doc.root.node_rev.0)),
        file_rev_after,
        root_before,
        root_after,
        committed: Some(committed),
    })
}

/// Land the staged temp (or create-with-parents on a new subtree) under the lock.
fn commit_staged(
    root: &fs::WorkspaceRoot,
    fs_path: &FsPath,
    path: &Path,
    staged: Staged,
    after_doc: &model::CandidateDocument,
) -> Result<(), Box<ErrorBody>> {
    match staged {
        Staged::Replace(staged) => staged.commit().map_err(|e| commit_io_to_wire(&e, path)),
        Staged::Birth(staged) => {
            let landed = match staged {
                Some(staged) => staged.commit(),
                None => fs::create_file(root, fs_path, after_doc),
            };
            if let Err(e) = landed {
                return Err(match e.kind() {
                    std::io::ErrorKind::AlreadyExists => cas_mismatch(
                        &absent_rev(),
                        &occupant_rev(root, path)?.unwrap_or_else(absent_rev),
                    ),
                    _ => io_to_wire(&e),
                });
            }
            Ok(())
        }
    }
}

/// Exactly one of the two premises rides the request.
fn premise_present(args: &ReplicateArgs) -> Result<(), Box<ErrorBody>> {
    match (&args.if_file_rev, args.if_absent) {
        (Some(_), false) | (None, true) => Ok(()),
        (Some(_), true) => Err(bad_request(
            "refused: `if_file_rev` and `if_absent` are two answers to one question on \
             `replicate` — send `if_file_rev` when the writing desk's commit replaced a file, \
             `if_absent: true` when it was the birth. Nothing was written",
        )),
        (None, false) => {
            let mut e = ErrorBody::new(ErrorCode::GuardRequired);
            e.path = Some(args.path.clone());
            e.message = Some(format!(
                "refused: this replicate names no state of {} that it replaces, so an edit made \
                 here could be lost. Resend with `if_file_rev` set to the rev the writing desk's \
                 commit replaced, or with `if_absent: true` when that commit was the birth. \
                 Nothing was written",
                args.path.0
            ));
            Err(Box::new(e))
        }
    }
}

/// Refuse any existing symlink along `path` (parent directory or target) so a
/// workspace symlink cannot escape the root or redirect into `.git/`,
/// `.meridian/`, or `meridian/armed-rules.md`.
fn no_symlink_in_path(root: &fs::WorkspaceRoot, path: &Path) -> Result<(), Box<ErrorBody>> {
    let mut cur = root.0.clone();
    for seg in path.0.split('/') {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let mut e = ErrorBody::new(ErrorCode::BadPath);
                e.path = Some(path.clone());
                e.message = Some(format!(
                    "refused: {} traverses a symbolic link (`{seg}`), which cannot confine a \
                     replicated write inside the workspace. Nothing was written",
                    path.0
                ));
                return Err(Box::new(e));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                let mut err = io_to_wire(&e);
                if err.path.is_none() {
                    err.path = Some(path.clone());
                }
                return Err(err);
            }
        }
    }
    Ok(())
}

/// A rule page this desk armed changes only with its attestation, which is
/// this desk's own: a peer's bytes under it would leave the armed row red.
/// Reads `meridian/armed-rules.md` directly via `policy::armed::parse_artifact`
/// (no Starlark compilation, no scope filtering), fails closed when
/// `meridian/attested` is present with a missing, corrupt, or zero-row
/// (disarmed) artifact, and matches paths ASCII-case-insensitively.
fn refuse_armed_page(root: &fs::WorkspaceRoot, path: &Path) -> Result<(), Box<ErrorBody>> {
    if !crate::armed_disk::once_armed(root) {
        return Ok(());
    }
    let Some(artifact_bytes) = crate::armed_disk::read_artifact(root) else {
        let mut e = ErrorBody::new(ErrorCode::BindingBreak);
        e.path = Some(path.clone());
        e.message = Some(
            "refused: this workspace is armed (`meridian/attested` is present) but \
             `meridian/armed-rules.md` is missing or unreadable; failing closed. Nothing was \
             written"
                .to_string(),
        );
        return Err(Box::new(e));
    };
    let parsed = match policy::armed::parse_artifact(&artifact_bytes) {
        Ok(parsed) => parsed,
        Err(corrupt) => {
            let mut e = ErrorBody::new(ErrorCode::BindingBreak);
            e.path = Some(path.clone());
            e.message = Some(format!(
                "refused: this workspace is armed but `meridian/armed-rules.md` is corrupt ({}); \
                 failing closed. Nothing was written",
                corrupt.detail
            ));
            return Err(Box::new(e));
        }
    };
    if parsed.rows().is_empty() {
        let mut e = ErrorBody::new(ErrorCode::BindingBreak);
        e.path = Some(path.clone());
        e.message = Some(
            "refused: this workspace is armed (`meridian/attested` is present) but \
             `meridian/armed-rules.md` attests zero rows (disarmed without attestation); failing \
             closed. Nothing was written"
                .to_string(),
        );
        return Err(Box::new(e));
    }
    if !parsed
        .rows()
        .iter()
        .any(|row| row.page().eq_ignore_ascii_case(&path.0))
    {
        return Ok(());
    }
    let mut e = ErrorBody::new(ErrorCode::BindingBreak);
    e.path = Some(path.clone());
    e.message = Some(format!(
        "refused: {} is a rule page armed on this desk, and a peer's bytes under it would break \
         its attestation. Nothing was written, and a resend meets the same refusal: the page \
         reaches this desk through git and is re-armed here",
        path.0
    ));
    Err(Box::new(e))
}

/// The live file still holds the bytes the premise was judged on.
fn still_at_premise(
    root: &fs::WorkspaceRoot,
    path: &Path,
    loaded: &model::Document,
) -> Result<(), Box<ErrorBody>> {
    let live = read_live_bytes(root, path)?;
    if live.as_deref() == Some(loaded.raw.as_bytes()) {
        return Ok(());
    }
    let actual = NodeRev(load_doc(root, path)?.root.node_rev.0);
    Err(cas_mismatch(
        &NodeRev(loaded.root.node_rev.0.clone()),
        &actual,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::before_commit_lock;
    use super::*;

    const HERE: &str = "# Card\n\nas committed\n";
    const PEER: &str = "# Card\n\nas committed\n\nfrom the peer\n";
    const EDIT: &str = "# Card\n\nas committed\n\nan edit made here\n";

    fn rev(body: &str) -> NodeRev {
        NodeRev(
            model::candidate_of_body("card.md", body.to_owned())
                .document()
                .root
                .node_rev
                .0
                .clone(),
        )
    }

    fn args(if_file_rev: Option<NodeRev>) -> ReplicateArgs {
        ReplicateArgs {
            path: Path("card.md".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_absent: if_file_rev.is_none(),
            if_file_rev,
            actor: None,
            now: None,
        }
    }

    /// An edit that lands after the premise was judged and before the lock.
    #[test]
    fn an_edit_between_the_load_and_the_lock_stands() {
        for premise in [Some(rev(HERE)), None] {
            let dir = tempfile::tempdir().expect("tempdir");
            let file = dir.path().join("card.md");
            if premise.is_some() {
                std::fs::write(&file, HERE).expect("seed");
            }
            let root = fs::WorkspaceRoot(dir.path().to_path_buf());
            let edited = file.clone();
            before_commit_lock(move || std::fs::write(&edited, EDIT).expect("edit"));

            let refused = replicate(&root, None, &args(premise), None, None)
                .expect_err("the premise no longer holds");
            assert_eq!(refused.code, ErrorCode::CasMismatch);
            assert_eq!(refused.actual, Some(rev(EDIT)));
            assert_eq!(std::fs::read_to_string(&file).expect("read"), EDIT);
            let left = std::fs::read_dir(dir.path())
                .expect("list")
                .filter(|entry| {
                    let name = entry.as_ref().expect("entry").file_name();
                    name.to_string_lossy().contains("tmp")
                })
                .count();
            assert_eq!(left, 0, "no temp file stays behind");
        }
    }

    /// P1 (PR #603 review round 5): while a concurrent writer holds
    /// `.meridian/write.lock` with an active `overlay_journal`, a no-op
    /// `replicate` (bytes already standing) must NOT call `observed_root`
    /// (`DoorPlane::chain_head` -> `WorkspaceRing::settle` -> `mark_overlay_moves`)
    /// before taking `.meridian/write.lock`.
    #[test]
    fn noop_replicate_does_not_settle_while_writer_holds_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("card.md");
        std::fs::write(&file, HERE).expect("seed");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());

        let cache = Arc::new(Mutex::new(fs::DomainCache::new()));
        {
            let mut guard = cache.lock().expect("lock");
            guard.root(&root).expect("baseline");
            guard.mark_overlay_moves();
        }
        // Concurrent writer holds `.meridian/write.lock` during its commit hold.
        let _writer_flock = acquire_write_lock(&root).expect("writer acquires write.lock");

        let observe_called = AtomicBool::new(false);
        let observe = || {
            observe_called.store(true, Ordering::SeqCst);
            let mut guard = cache.lock().expect("lock");
            guard.mark_overlay_moves();
            guard.overlay_root()
        };
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let noop_args = ReplicateArgs {
            path: Path("card.md".into()),
            body: HERE.to_owned(),
            rev: rev(HERE),
            if_file_rev: Some(rev(HERE)),
            if_absent: false,
            actor: None,
            now: None,
        };

        let refused = replicate(&root, None, &noop_args, Some(door), None)
            .expect_err("no-op replicate must take write.lock before observed_root/settle");
        assert_eq!(refused.code, ErrorCode::WorkspaceBusy);
        assert!(
            !observe_called.load(Ordering::SeqCst),
            "observed_root / settle must never run while another writer holds write.lock"
        );
    }

    /// A concurrent edit landing before the no-op branch acquires
    /// `.meridian/write.lock` must refuse `cas_mismatch` rather than falsely
    /// answering ok no-op.
    #[test]
    fn noop_replicate_rechecks_premise_under_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("card.md");
        std::fs::write(&file, HERE).expect("seed");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());

        let edited = file.clone();
        before_commit_lock(move || std::fs::write(&edited, EDIT).expect("edit"));

        let noop_args = ReplicateArgs {
            path: Path("card.md".into()),
            body: HERE.to_owned(),
            rev: rev(HERE),
            if_file_rev: Some(rev(HERE)),
            if_absent: false,
            actor: None,
            now: None,
        };
        let refused = replicate(&root, None, &noop_args, None, None)
            .expect_err("file moved before lock: must not return stale no-op ok");
        assert_eq!(refused.code, ErrorCode::CasMismatch);
        assert_eq!(refused.actual, Some(rev(EDIT)));
    }

    const RULE_PAGE: &str = "rules/frozen-guide.md";
    const RULE_BODY: &str = "---\ntags: [type/rule, rules/check]\nid: frozen.guide\npaths:\n  - guide.md\n\
        ---\n\n# frozen guide\n\n```starlark\ndef check_change(change):\n    refuse(message = \"no\", \
        passing = \"leave it\")\n```\n";

    fn arm_rule_page(root: &fs::WorkspaceRoot, arm_root: &policy::armed::ArmRoot) {
        let write = |rel: &str, body: &str| {
            let path = root.0.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, body).expect("write");
        };
        let index = policy::RuleIndex::discover([policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: RULE_PAGE,
            bytes: RULE_BODY,
        }]);
        let artifact = policy::armed::arm(
            &index,
            arm_root,
            [policy::armed::ArmRequest {
                id: policy::RuleId::parse("frozen.guide").expect("id"),
                mode: policy::armed::Mode::Block,
                attested_rev: policy::page_rev(RULE_BODY),
            }],
            &crate::armed_disk::DiskPages::new(root),
            policy::CheckLimits::default(),
        )
        .expect("arm");
        write(fs::domain::ARMED_RULES_PATH, &artifact.render());
        write(fs::domain::ATTESTED_MARKER_PATH, "");
    }

    /// Round-1 Row 2 + P2: a rule page armed between the off-lock check and
    /// `acquire_write_lock` must still refuse `binding_break` under the lock
    /// and leave the armed page untouched.
    #[test]
    fn armed_page_between_precheck_and_lock_refuses_single_replicate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let page = dir.path().join(RULE_PAGE);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("dir");
        std::fs::write(&page, RULE_BODY).expect("seed");

        let moved = format!("{RULE_BODY}\nmore from peer\n");
        let req = ReplicateArgs {
            path: Path(RULE_PAGE.into()),
            body: moved.clone(),
            rev: rev(&moved),
            if_file_rev: Some(rev(RULE_BODY)),
            if_absent: false,
            actor: None,
            now: None,
        };
        let arm_root = root.clone();
        before_commit_lock(move || arm_rule_page(&arm_root, &policy::armed::ArmRoot::workspace()));

        let refused = replicate(&root, None, &req, None, None)
            .expect_err("page armed before lock must refuse binding_break");
        assert_eq!(refused.code, ErrorCode::BindingBreak);
        assert_eq!(refused.path, Some(Path(RULE_PAGE.into())));
        assert_eq!(std::fs::read_to_string(&page).expect("read"), RULE_BODY);
    }

    /// Round-1 Row 2: once `meridian/attested` exists, a missing, corrupt, or
    /// zero-row (disarmed) `meridian/armed-rules.md` fails closed
    /// (`binding_break`) instead of letting peer bytes through.
    #[test]
    fn armed_artifact_fails_closed_on_missing_corrupt_and_disarmed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let card = dir.path().join("card.md");
        std::fs::write(&card, HERE).expect("seed");
        std::fs::create_dir_all(dir.path().join("meridian")).expect("meridian dir");
        std::fs::write(dir.path().join(fs::domain::ATTESTED_MARKER_PATH), "").expect("marker");

        // Missing artifact -> fail closed.
        let missing = replicate(&root, None, &args(Some(rev(HERE))), None, None)
            .expect_err("missing artifact on once-armed desk must fail closed");
        assert_eq!(missing.code, ErrorCode::BindingBreak);
        assert_eq!(std::fs::read_to_string(&card).expect("read"), HERE);

        // Corrupt artifact -> fail closed.
        std::fs::write(
            dir.path().join(fs::domain::ARMED_RULES_PATH),
            "not valid armed rules",
        )
        .expect("corrupt artifact");
        let corrupt = replicate(&root, None, &args(Some(rev(HERE))), None, None)
            .expect_err("corrupt artifact on once-armed desk must fail closed");
        assert_eq!(corrupt.code, ErrorCode::BindingBreak);
        assert_eq!(std::fs::read_to_string(&card).expect("read"), HERE);

        // Zero-row (disarmed) artifact -> fail closed.
        let empty_index = policy::RuleIndex::discover(std::iter::empty::<policy::PageRef<'_>>());
        let empty_artifact = policy::armed::arm(
            &empty_index,
            &policy::armed::ArmRoot::workspace(),
            std::iter::empty(),
            &crate::armed_disk::DiskPages::new(&root),
            policy::CheckLimits::default(),
        )
        .expect("empty artifact");
        std::fs::write(
            dir.path().join(fs::domain::ARMED_RULES_PATH),
            empty_artifact.render(),
        )
        .expect("zero-row artifact");
        let disarmed = replicate(&root, None, &args(Some(rev(HERE))), None, None)
            .expect_err("zero-row artifact on once-armed desk must fail closed");
        assert_eq!(disarmed.code, ErrorCode::BindingBreak);
        assert_eq!(std::fs::read_to_string(&card).expect("read"), HERE);
    }

    /// Round-1 Row 2: armed-page matching checks all rows regardless of row
    /// scope (subtree-armed rule pages cannot be overwritten) and matches
    /// ASCII-case-insensitively (closing APFS case-variant bypass).
    #[test]
    fn armed_page_subtree_scoped_and_case_insensitive_refuse_binding_break() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let page = dir.path().join(RULE_PAGE);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("dir");
        std::fs::write(&page, RULE_BODY).expect("seed rule");

        // Armed for subtree `docs/sub` — outside `rules/frozen-guide.md`.
        arm_rule_page(
            &root,
            &policy::armed::ArmRoot::parse("docs/sub").expect("subtree arm root"),
        );

        let moved = format!("{RULE_BODY}\nmore from peer\n");
        let subtree_req = ReplicateArgs {
            path: Path(RULE_PAGE.into()),
            body: moved.clone(),
            rev: rev(&moved),
            if_file_rev: Some(rev(RULE_BODY)),
            if_absent: false,
            actor: None,
            now: None,
        };
        let subtree = replicate(&root, None, &subtree_req, None, None)
            .expect_err("subtree-armed rule page must refuse binding_break");
        assert_eq!(subtree.code, ErrorCode::BindingBreak);
        assert_eq!(subtree.path, Some(Path(RULE_PAGE.into())));
        assert_eq!(std::fs::read_to_string(&page).expect("read"), RULE_BODY);

        let upper_req = ReplicateArgs {
            path: Path("RULES/FROZEN-GUIDE.MD".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_file_rev: None,
            if_absent: true,
            actor: None,
            now: None,
        };
        let upper = replicate(&root, None, &upper_req, None, None)
            .expect_err("case variant of armed page must refuse binding_break");
        assert_eq!(upper.code, ErrorCode::BindingBreak);
        assert_eq!(upper.path, Some(Path("RULES/FROZEN-GUIDE.MD".into())));
    }

    /// Round-1 Row 3: a symlinked parent directory or target file (either
    /// present off-lock or swapped in before `.meridian/write.lock`) must
    /// refuse `bad_path` without writing outside the workspace.
    #[test]
    fn symlink_in_path_refuses_bad_path_off_lock_and_under_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("symlink");

        // Off-lock symlinked parent dir.
        let req = ReplicateArgs {
            path: Path("escape/pwn.md".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_file_rev: None,
            if_absent: true,
            actor: None,
            now: None,
        };
        let refused = replicate(&root, None, &req, None, None)
            .expect_err("symlink parent must refuse bad_path");
        assert_eq!(refused.code, ErrorCode::BadPath);
        assert_eq!(refused.path, Some(Path("escape/pwn.md".into())));
        assert!(!outside.path().join("pwn.md").exists());

        // Off-lock symlinked target file.
        let outside_target = outside.path().join("secret.md");
        std::fs::write(&outside_target, HERE).expect("seed outside");
        std::os::unix::fs::symlink(&outside_target, dir.path().join("link.md")).expect("symlink");
        let link_req = ReplicateArgs {
            path: Path("link.md".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_file_rev: Some(rev(HERE)),
            if_absent: false,
            actor: None,
            now: None,
        };
        let link_refused = replicate(&root, None, &link_req, None, None)
            .expect_err("symlink target must refuse bad_path");
        assert_eq!(link_refused.code, ErrorCode::BadPath);
        assert_eq!(link_refused.path, Some(Path("link.md".into())));
        assert_eq!(
            std::fs::read_to_string(&outside_target).expect("read outside"),
            HERE
        );

        // TOCTOU: parent dir swapped to symlink between off-lock check and lock.
        let race_link = dir.path().join("race_escape");
        let race_outside = outside.path().to_path_buf();
        before_commit_lock(move || {
            std::os::unix::fs::symlink(&race_outside, &race_link).expect("race symlink");
        });
        let race_req = ReplicateArgs {
            path: Path("race_escape/pwn2.md".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_file_rev: None,
            if_absent: true,
            actor: None,
            now: None,
        };
        let race_refused = replicate(&root, None, &race_req, None, None)
            .expect_err("symlink swapped before lock must refuse bad_path");
        assert_eq!(race_refused.code, ErrorCode::BadPath);
        assert_eq!(race_refused.path, Some(Path("race_escape/pwn2.md".into())));
        assert!(!outside.path().join("pwn2.md").exists());
    }
}
