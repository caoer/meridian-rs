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
    overlay_reserved, path_confined, read_live_bytes,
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
    let root_before = observed_root(root, &door)?;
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

/// A rule page this desk armed changes only with its attestation, which is
/// this desk's own: a peer's bytes under it would leave the armed row red.
fn refuse_armed_page(root: &fs::WorkspaceRoot, path: &Path) -> Result<(), Box<ErrorBody>> {
    let law = crate::armed_disk::resolve_at(root, &path.0);
    if !law.armed_pages().any(|page| page == path.0) {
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
}
