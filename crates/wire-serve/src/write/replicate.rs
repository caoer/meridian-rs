//! The replication door (wire-contract § A.14): whole-file bytes a peer desk
//! committed, landed verbatim, in single-file or bounded batch (`replicate.batch`)
//! form.
//!
//! The rules that judge a write ran on the desk that took it, and a rule that
//! changed bytes here would fork the record. So this door translates nothing
//! and runs neither middleware nor conventions, and it is the one door where
//! the `meridian-lock` bytes may differ from the pre-image without a pin of
//! this call: the peer's engine minted them.

use std::collections::HashSet;
use std::path::Path as FsPath;
use std::time::Instant;

use wire::{
    CasMemberState, DeltaFrame, ErrorBody, ErrorCode, NodeRev, Path, ReplicatedFile, ResponseBody,
    Root,
};

use super::{
    Guards, ResidentDoor, absent_rev, acquire_write_lock, assemble_delta, cas_mismatch, close_hold,
    commit_io_to_wire_in_root, door_cache, io_to_wire, machinery_contained,
    occupant_rev, overlay_reserved, path_confined, read_live_bytes, settled_root,
};
use crate::{bad_request, load_doc};

/// Maximum number of files in one `replicate` batch (§ A.14).
pub const MAX_REPLICATE_BATCH_FILES: usize = 64;

/// Maximum total `body` bytes across one `replicate` batch (§ A.14): 16 MiB.
pub const MAX_REPLICATE_BATCH_BYTES: usize = 16 * 1024 * 1024;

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

/// One member of a `replicate` batch request (§ A.14, cap `replicate.batch`).
#[derive(Debug, Clone)]
pub struct ReplicateFileArgs {
    pub path: Path,
    /// The whole file, verbatim.
    pub body: String,
    /// The file rev the writing desk's engine answered for `body`.
    pub rev: NodeRev,
    /// The rev the writing desk's commit replaced; exactly one of this and
    /// `if_absent`.
    pub if_file_rev: Option<NodeRev>,
    pub if_absent: bool,
}

/// A bounded multi-file `replicate` batch request (§ A.14).
#[derive(Debug, Clone)]
pub struct ReplicateBatchArgs {
    pub files: Vec<ReplicateFileArgs>,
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

/// What a batch replicated write landed.
#[derive(Debug)]
pub struct ReplicateBatchOutcome {
    /// One entry per request member, in request order.
    pub files: Vec<ReplicatedFile>,
    pub root_before: Root,
    pub root_after: Root,
    /// `None` when every member already stood here byte-identical under its
    /// holding premise.
    pub committed: Option<DeltaFrame>,
}

/// Project a landed single replication into its wire response body.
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

/// Project a landed batch replication into its wire response body.
#[must_use]
pub fn replicate_batch_response(out: &ReplicateBatchOutcome) -> ResponseBody {
    ResponseBody::ReplicateBatch {
        files: out.files.clone(),
        root_before: out.root_before.clone(),
        root_after: out.root_after.clone(),
        seq: out.committed.as_ref().map(|frame| frame.delta.seq),
    }
}

/// The single candidate-minting site for the verbatim replication door (both
/// single and batch forms), keeping one `Door::Verbatim` census row in
/// `u12_door_enumeration`.
fn verbatim_candidate(path: &Path, body: String) -> model::CandidateDocument {
    model::candidate_of_body(&path.0, body)
}

/// The temp file waiting for its rename.
enum Staged {
    Replace(fs::StagedReplace),
    /// `None`: the parent directory does not exist yet, and is made under the
    /// lock once every guard has passed.
    Birth(Option<fs::StagedCreate>),
    /// Member already stands byte-identical under a holding premise in a mixed
    /// batch: its premise is re-verified under the lock and no file is written.
    Unchanged,
}

/// Land a peer desk's committed bytes at `args.path` (§ A.14).
///
/// Staging and its fsync run before the write flock. Under it, the armed-page
/// binding check runs again, followed by one memo hold covering the premise
/// re-check, the rename and the overlay.
///
/// # Errors
/// The refusals of § A.14. In every refusal except `io_error` nothing was
/// written; on `io_error` after the rename (directory fsync or post-rename
/// memo overlay/close), bytes may already have landed on disk.
#[allow(clippy::too_many_lines)]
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
    premise_present(&args.path, args.if_file_rev.as_ref(), args.if_absent)?;

    let after_doc = verbatim_candidate(&args.path, args.body.clone());
    let file_rev_after = NodeRev(after_doc.document().root.node_rev.0.clone());
    if file_rev_after != args.rev {
        let mut e = bad_request(format!(
            "refused: `body` for {} hashes to {}, and `rev` says the writing desk committed {} — \
             the bytes were cut or changed on the way. Nothing was written. Fetch the file from \
             the writing desk again and resend it whole",
            args.path.0, file_rev_after.0, args.rev.0
        ));
        e.path = Some(args.path.clone());
        return Err(e);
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
                return Err(cas_mismatch_at(&args.path, expected, &actual));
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
        let standing = settled_root(root, seq, &door, [&args.path])?;
        return Ok(ReplicateOutcome {
            file_rev_before: args.if_file_rev.clone(),
            file_rev_after,
            root_before: standing.clone(),
            root_after: standing,
            committed: None,
        });
    }
    let stage_phase = timing::op::phase("replicate.stage");
    let staged = match &before {
        Some(doc) => Staged::Replace(
            fs::stage_replace(root, fs_path, doc.raw.as_bytes(), &after_doc).map_err(|e| {
                with_path(commit_io_to_wire_in_root(root, &e, &args.path), &args.path)
            })?,
        ),
        None => Staged::Birth(
            fs::stage_create_if_parent_exists(root, fs_path, &after_doc)
                .map_err(|e| with_path(io_to_wire(&e), &args.path))?,
        ),
    };
    stage_phase.stop();

    #[cfg(test)]
    super::run_before_commit_lock();

    let flock = acquire_write_lock(root)?;
    let hold_phase = timing::op::phase("replicate.hold");
    no_symlink_in_path(root, &args.path)?;
    refuse_armed_page(root, &args.path)?;
    let root_before = settled_root(root, seq, &door, [&args.path])?;
    if matches!(staged, Staged::Birth(_)) {
        // Prune stale move journals under write.lock BEFORE door.hold and
        // BEFORE fs::create_file (which creates parent dirs), so recreating an
        // externally deleted OLD dir cannot inherit a stale journal and daemon
        // readers are not held (`move.md` §9).
        crate::relocate::prune_stale_move_journals(root);
    }
    let guards = Guards {
        if_root: None,
        premises: &[],
    };
    let pending_syncs;
    let mut memo = door.hold(root, guards, &[&args.path])?;
    if let Some(doc) = &before {
        still_at_premise(root, &args.path, doc)?;
        let pre = || vec![(args.path.0.as_str(), doc.raw.as_bytes())];
        crate::seq::pre_commit(seq, &flock, pre);
    }
    let land_phase = timing::op::phase("replicate.land");
    pending_syncs = commit_staged(root, fs_path, &args.path, staged, &after_doc)?;
    land_phase.stop();
    let overlay_phase = timing::op::phase("replicate.overlay");
    let written = [(&args.path.0 as &str, after_doc.raw())];
    overlay_reserved(&mut memo, &written)?;
    let (root_after, publish) = close_hold(memo, seq, &written)?;
    overlay_phase.stop();
    hold_phase.stop();
    pending_syncs.flush();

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

/// Land a bounded batch of peer-committed files atomically under one write
/// flock and one memo hold (§ A.14, cap `replicate.batch`).
///
/// Off-lock: enforces bounds (64 files, 16 MiB total body bytes), path laws,
/// rev hashes, armed-page checks, live premise inspection, and temp staging +
/// fsync. Under `.meridian/write.lock` + one memo hold: re-checks armed pages
/// for every member, re-verifies every member's live premise, commits through
/// [`fs::StagedSet::commit`] (per-member pre-rename verify + safe rollback),
/// overlays all landed files, and emits ONE `seq` and ONE `replicated: true`
/// `DeltaFrame` in request order.
///
/// # Errors
/// The refusals of § A.14. Every per-member refusal sets `error.path`; batch
/// `cas_mismatch` additionally populates `error.files` for all N members in
/// request order. In every refusal except `io_error` nothing stays written
/// (on `write_conflict`, already-renamed members are rolled back unless
/// another writer saved them meanwhile); on `io_error` after the first rename,
/// bytes may already have landed on disk.
#[allow(clippy::too_many_lines)]
pub fn replicate_batch(
    root: &fs::WorkspaceRoot,
    seq: Option<&dyn crate::seq::SeqSink>,
    args: &ReplicateBatchArgs,
    supplied: Option<ResidentDoor<'_>>,
    deadline: Option<Instant>,
) -> Result<ReplicateBatchOutcome, Box<ErrorBody>> {
    check_batch_bounds(&args.files)?;

    let mut prepared: Vec<PreparedMember<'_>> = Vec::with_capacity(args.files.len());
    for item in &args.files {
        path_confined(root, &item.path)?;
        machinery_contained(&item.path)?;
        no_symlink_in_path(root, &item.path)?;
        premise_present(&item.path, item.if_file_rev.as_ref(), item.if_absent)?;

        let after_doc = verbatim_candidate(&item.path, item.body.clone());
        let file_rev_after = NodeRev(after_doc.document().root.node_rev.0.clone());
        if file_rev_after != item.rev {
            let mut e = bad_request(format!(
                "refused: `body` for {} hashes to {}, and `rev` says the writing desk committed \
                 {} — the bytes were cut or changed on the way. Nothing was written. Fetch the \
                 file from the writing desk again and resend it whole",
                item.path.0, file_rev_after.0, item.rev.0
            ));
            e.path = Some(item.path.clone());
            return Err(e);
        }
        prepared.push(PreparedMember {
            item,
            after_doc,
            file_rev_after,
            before: None,
        });
    }

    let path_refs: Vec<&Path> = args.files.iter().map(|f| &f.path).collect();
    refuse_armed_pages(root, &path_refs)?;

    let mut door = door_cache(root, supplied);
    door.deadline = deadline;

    let befores = inspect_batch_premises(root, &args.files)?;
    for (member, before) in prepared.iter_mut().zip(befores) {
        member.before = before;
    }

    let all_unchanged = prepared.iter().all(|m| {
        m.before
            .as_ref()
            .is_some_and(|doc| doc.raw.as_str() == m.item.body.as_str())
    });
    if all_unchanged {
        #[cfg(test)]
        super::run_before_commit_lock();

        let _flock = acquire_write_lock(root)?;
        for path in &path_refs {
            no_symlink_in_path(root, path)?;
        }
        refuse_armed_pages(root, &path_refs)?;
        verify_batch_premises_under_lock(root, &prepared)?;
        let standing = settled_root(root, seq, &door, path_refs.iter().copied())?;
        let files = prepared
            .iter()
            .map(|m| ReplicatedFile {
                path: m.item.path.clone(),
                file_rev_before: m.item.if_file_rev.clone(),
                file_rev_after: m.file_rev_after.clone(),
            })
            .collect();
        return Ok(ReplicateBatchOutcome {
            files,
            root_before: standing.clone(),
            root_after: standing,
            committed: None,
        });
    }

    let stage_phase = timing::op::phase("replicate.stage");
    let mut staged_slots: Vec<Staged> = Vec::with_capacity(prepared.len());
    for m in &prepared {
        let fs_path = FsPath::new(&m.item.path.0);
        let slot = match &m.before {
            Some(doc) if doc.raw.as_str() == m.item.body.as_str() => Staged::Unchanged,
            Some(doc) => Staged::Replace(
                fs::stage_replace(root, fs_path, doc.raw.as_bytes(), &m.after_doc).map_err(
                    |e| {
                        with_path(
                            commit_io_to_wire_in_root(root, &e, &m.item.path),
                            &m.item.path,
                        )
                    },
                )?,
            ),
            None => Staged::Birth(
                fs::stage_create_if_parent_exists(root, fs_path, &m.after_doc)
                    .map_err(|e| with_path(io_to_wire(&e), &m.item.path))?,
            ),
        };
        staged_slots.push(slot);
    }
    stage_phase.stop();

    #[cfg(test)]
    super::run_before_commit_lock();

    let flock = acquire_write_lock(root)?;
    let hold_phase = timing::op::phase("replicate.hold");
    // Order law (§ A.14): re-check symlink confinement and armed pages FIRST
    // under `.meridian/write.lock`, then re-verify all premises inside the
    // memo hold, BEFORE the first rename.
    for path in &path_refs {
        no_symlink_in_path(root, path)?;
    }
    refuse_armed_pages(root, &path_refs)?;
    let root_before = settled_root(root, seq, &door, path_refs.iter().copied())?;
    if staged_slots.iter().any(|s| matches!(s, Staged::Birth(_))) {
        // Prune stale move journals under write.lock BEFORE door.hold and
        // BEFORE fs::stage_create (which runs create_dir_all(parent)), so
        // recreating an externally deleted OLD dir cannot inherit a stale
        // journal and daemon readers are not held (`move.md` §9).
        crate::relocate::prune_stale_move_journals(root);
    }
    let guards = Guards {
        if_root: None,
        premises: &[],
    };
    let pending_syncs;
    let mut memo = door.hold(root, guards, &path_refs)?;
    verify_batch_premises_under_lock(root, &prepared)?;

    let land_phase = timing::op::phase("replicate.land");
    let mut entries: Vec<fs::StagedEntry> = Vec::with_capacity(prepared.len());
    for (m, slot) in prepared.iter().zip(staged_slots) {
        match slot {
            Staged::Replace(staged) => entries.push(fs::StagedEntry::Replace(staged)),
            Staged::Birth(Some(staged)) => entries.push(fs::StagedEntry::Create(staged)),
            Staged::Birth(None) => {
                let staged = fs::stage_create(root, FsPath::new(&m.item.path.0), &m.after_doc)
                    .map_err(|e| with_path(io_to_wire(&e), &m.item.path))?;
                entries.push(fs::StagedEntry::Create(staged));
            }
            Staged::Unchanged => {}
        }
    }

    crate::seq::pre_commit(seq, &flock, || {
        prepared
            .iter()
            .filter_map(|m| {
                let doc = m.before.as_ref()?;
                (doc.raw.as_str() != m.item.body.as_str())
                    .then_some((m.item.path.0.as_str(), doc.raw.as_bytes()))
            })
            .collect()
    });
    pending_syncs = fs::StagedSet::from_staged(entries)
        .commit_defer_dir_sync()
        .map_err(|e| {
            let moved = fs::write_conflict_path(&e)
                .and_then(|p| p.strip_prefix(&root.0).ok())
                .map(|p| Path(p.to_string_lossy().into_owned()));
            let fallback = moved.as_ref().unwrap_or(&args.files[0].path);
            with_path(commit_io_to_wire_in_root(root, &e, fallback), fallback)
        })?;
    land_phase.stop();

    let overlay_phase = timing::op::phase("replicate.overlay");
    let written: Vec<(&str, &str)> = prepared
        .iter()
        .filter(|m| {
            m.before
                .as_ref()
                .is_none_or(|doc| doc.raw.as_str() != m.item.body.as_str())
        })
        .map(|m| (m.item.path.0.as_str(), m.after_doc.raw()))
        .collect();
    overlay_reserved(&mut memo, &written)?;
    let (root_after, publish) = close_hold(memo, seq, &written)?;
    overlay_phase.stop();
    hold_phase.stop();
    pending_syncs.flush();

    let delta_files: Vec<wire::DeltaFile> = prepared
        .iter()
        .filter_map(|m| {
            model::delta::file_delta(m.before.as_ref(), Some(m.after_doc.document()))
                .map(|fd| wire_map::project_file_delta(&m.item.path.0, &fd))
        })
        .collect();
    let number = crate::seq::allocate(seq, &flock, &root_before, &root_after, &delta_files);
    let mut committed = assemble_delta(
        number,
        root_before.clone(),
        root_after.clone(),
        args.actor.clone(),
        args.now.clone(),
        delta_files,
    );
    committed.replicated = true;
    crate::seq::publish(publish, &flock, &committed);

    let files = prepared
        .into_iter()
        .map(|m| ReplicatedFile {
            path: m.item.path.clone(),
            file_rev_before: m.before.map(|doc| NodeRev(doc.root.node_rev.0)),
            file_rev_after: m.file_rev_after,
        })
        .collect();
    Ok(ReplicateBatchOutcome {
        files,
        root_before,
        root_after,
        committed: Some(committed),
    })
}

struct PreparedMember<'a> {
    item: &'a ReplicateFileArgs,
    after_doc: model::CandidateDocument,
    file_rev_after: NodeRev,
    before: Option<model::Document>,
}

/// Enforce the off-lock batch bounds and pairwise-distinct path law (§ A.14).
fn check_batch_bounds(files: &[ReplicateFileArgs]) -> Result<(), Box<ErrorBody>> {
    if files.is_empty() {
        return Err(bad_request(
            "`files` must carry at least one member on `replicate` (§ A.14). Nothing was written",
        ));
    }
    if files.len() > MAX_REPLICATE_BATCH_FILES {
        return Err(bad_request(format!(
            "refused: `replicate` batch has {} members, exceeding the bound of \
             {MAX_REPLICATE_BATCH_FILES} files (§ A.14). Split the batch and resend. Nothing was \
             written",
            files.len()
        )));
    }
    let mut total_bytes: usize = 0;
    let mut seen: HashSet<&str> = HashSet::with_capacity(files.len());
    for item in files {
        if !seen.insert(item.path.0.as_str()) {
            let mut e = bad_request(format!(
                "replicate batch paths must be pairwise distinct: `{}` appears twice (§ A.14). \
                 Nothing was written",
                item.path.0
            ));
            e.path = Some(item.path.clone());
            return Err(e);
        }
        total_bytes = total_bytes.saturating_add(item.body.len());
        if total_bytes > MAX_REPLICATE_BATCH_BYTES {
            return Err(bad_request(format!(
                "refused: `replicate` batch body total exceeds the bound of 16 MiB \
                 ({MAX_REPLICATE_BATCH_BYTES} bytes) (§ A.14). Split the batch and resend. \
                 Nothing was written"
            )));
        }
    }
    Ok(())
}

/// Outcome of inspecting one batch member's live premise on disk.
enum PremiseCheck {
    Matched(Option<model::Document>, CasMemberState),
    Mismatch {
        state: CasMemberState,
        actual_top: NodeRev,
    },
    NonCasError {
        err: Box<ErrorBody>,
        state: CasMemberState,
    },
}

/// Inspect every member's live premise on disk. When any member has a
/// `cas_mismatch`, returns `cas_mismatch` carrying top-level
/// `path`/`expected`/`actual` for the first mismatch AND `error.files` for ALL
/// N members in request order so a lost-answer resend classifies the whole
/// batch in one round-trip.
fn inspect_batch_premises(
    root: &fs::WorkspaceRoot,
    files: &[ReplicateFileArgs],
) -> Result<Vec<Option<model::Document>>, Box<ErrorBody>> {
    let mut checks = Vec::with_capacity(files.len());
    for item in files {
        checks.push(inspect_one_premise(root, item));
    }

    let mut first_mismatch: Option<(Path, NodeRev, NodeRev)> = None;
    for c in &checks {
        if let PremiseCheck::Mismatch { state, actual_top } = c {
            first_mismatch = Some((
                state.path.clone(),
                state.expected.clone(),
                actual_top.clone(),
            ));
            break;
        }
    }

    if let Some((path, expected, actual)) = first_mismatch {
        let states: Vec<CasMemberState> = checks
            .into_iter()
            .map(|c| match c {
                PremiseCheck::Matched(_, s)
                | PremiseCheck::Mismatch { state: s, .. }
                | PremiseCheck::NonCasError { state: s, .. } => s,
            })
            .collect();
        let mut e = cas_mismatch_at(&path, &expected, &actual);
        e.files = Some(states);
        return Err(e);
    }

    let mut docs = Vec::with_capacity(checks.len());
    for c in checks {
        match c {
            PremiseCheck::Matched(doc, _) => docs.push(doc),
            PremiseCheck::NonCasError { err, .. } => return Err(err),
            PremiseCheck::Mismatch { .. } => unreachable!("handled above"),
        }
    }
    Ok(docs)
}

fn inspect_one_premise(root: &fs::WorkspaceRoot, item: &ReplicateFileArgs) -> PremiseCheck {
    match &item.if_file_rev {
        Some(expected) => match load_doc(root, &item.path) {
            Ok(doc) => {
                let actual = NodeRev(doc.root.node_rev.0.clone());
                let state = CasMemberState {
                    path: item.path.clone(),
                    expected: expected.clone(),
                    actual: Some(actual.clone()),
                };
                if actual == *expected {
                    PremiseCheck::Matched(Some(doc), state)
                } else {
                    PremiseCheck::Mismatch {
                        state,
                        actual_top: actual,
                    }
                }
            }
            Err(mut err) => {
                if err.path.is_none() {
                    err.path = Some(item.path.clone());
                }
                let actual = (err.code == ErrorCode::FileNotFound).then(absent_rev);
                let state = CasMemberState {
                    path: item.path.clone(),
                    expected: expected.clone(),
                    actual,
                };
                PremiseCheck::NonCasError { err, state }
            }
        },
        None => match std::fs::symlink_metadata(root.0.join(&item.path.0)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => PremiseCheck::Matched(
                None,
                CasMemberState {
                    path: item.path.clone(),
                    expected: absent_rev(),
                    actual: Some(absent_rev()),
                },
            ),
            Ok(_) => match occupant_rev(root, &item.path) {
                Ok(rev) => {
                    let actual_top = rev.clone().unwrap_or_else(absent_rev);
                    PremiseCheck::Mismatch {
                        state: CasMemberState {
                            path: item.path.clone(),
                            expected: absent_rev(),
                            actual: rev,
                        },
                        actual_top,
                    }
                }
                Err(mut err) => {
                    if err.path.is_none() {
                        err.path = Some(item.path.clone());
                    }
                    PremiseCheck::NonCasError {
                        err,
                        state: CasMemberState {
                            path: item.path.clone(),
                            expected: absent_rev(),
                            actual: None,
                        },
                    }
                }
            },
            Err(e) => PremiseCheck::NonCasError {
                err: with_path(io_to_wire(&e), &item.path),
                state: CasMemberState {
                    path: item.path.clone(),
                    expected: absent_rev(),
                    actual: None,
                },
            },
        },
    }
}

/// Fast under-lock premise re-check across all N members: compares raw bytes
/// against the off-lock loaded pre-image (or checks absence for births), and
/// falls back to [`inspect_batch_premises`] on any drift so the returned
/// `cas_mismatch` still carries `error.files` for every member.
fn verify_batch_premises_under_lock(
    root: &fs::WorkspaceRoot,
    prepared: &[PreparedMember<'_>],
) -> Result<(), Box<ErrorBody>> {
    let mut drifted = false;
    for m in prepared {
        match &m.before {
            Some(doc) => {
                let live =
                    read_live_bytes(root, &m.item.path).map_err(|e| with_path(e, &m.item.path))?;
                if live.as_deref() != Some(doc.raw.as_bytes()) {
                    drifted = true;
                    break;
                }
            }
            None => match std::fs::symlink_metadata(root.0.join(&m.item.path.0)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    drifted = true;
                    break;
                }
                Err(e) => return Err(with_path(io_to_wire(&e), &m.item.path)),
            },
        }
    }
    if !drifted {
        return Ok(());
    }
    let items: Vec<ReplicateFileArgs> = prepared.iter().map(|m| m.item.clone()).collect();
    inspect_batch_premises(root, &items)?;
    // If a file reverted back to its exact premise rev between the check and
    // re-inspection, bytes match and it is safe to proceed.
    Ok(())
}

/// Land the staged temp (or create-with-parents on a new subtree) under the lock.
fn commit_staged(
    root: &fs::WorkspaceRoot,
    fs_path: &FsPath,
    path: &Path,
    staged: Staged,
    after_doc: &model::CandidateDocument,
) -> Result<fs::PendingDirSyncs, Box<ErrorBody>> {
    match staged {
        Staged::Replace(staged) => staged
            .commit_defer_dir_sync()
            .map_err(|e| with_path(commit_io_to_wire_in_root(root, &e, path), path)),
        Staged::Birth(staged) => {
            let landed = match staged {
                Some(staged) => staged.commit_defer_dir_sync(),
                None => fs::create_file_defer_dir_sync(root, fs_path, after_doc),
            };
            match landed {
                Ok(syncs) => Ok(syncs),
                Err(e) => Err(match e.kind() {
                    std::io::ErrorKind::AlreadyExists => cas_mismatch_at(
                        path,
                        &absent_rev(),
                        &occupant_rev(root, path)?.unwrap_or_else(absent_rev),
                    ),
                    _ => with_path(io_to_wire(&e), path),
                }),
            }
        }
        Staged::Unchanged => Ok(fs::PendingDirSyncs::default()),
    }
}

/// Exactly one of the two premises rides the request.
fn premise_present(
    path: &Path,
    if_file_rev: Option<&NodeRev>,
    if_absent: bool,
) -> Result<(), Box<ErrorBody>> {
    match (if_file_rev, if_absent) {
        (Some(_), false) | (None, true) => Ok(()),
        (Some(_), true) => {
            let mut e = bad_request(
                "refused: `if_file_rev` and `if_absent` are two answers to one question on \
                 `replicate` — send `if_file_rev` when the writing desk's commit replaced a file, \
                 `if_absent: true` when it was the birth. Nothing was written",
            );
            e.path = Some(path.clone());
            Err(e)
        }
        (None, false) => {
            let mut e = ErrorBody::new(ErrorCode::GuardRequired);
            e.path = Some(path.clone());
            e.message = Some(format!(
                "refused: this replicate names no state of {} that it replaces, so an edit made \
                 here could be lost. Resend with `if_file_rev` set to the rev the writing desk's \
                 commit replaced, or with `if_absent: true` when that commit was the birth. \
                 Nothing was written",
                path.0
            ));
            Err(Box::new(e))
        }
    }
}

/// Refuse any existing symlink along `path` (parent directory or target) so a
/// workspace symlink cannot escape the root or redirect into `.git/` or
/// `meridian/armed-rules.md`.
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
            Err(e) => return Err(with_path(io_to_wire(&e), path)),
        }
    }
    Ok(())
}

/// A rule page this desk armed changes only with its attestation, which is
/// this desk's own: a peer's bytes under it would leave the armed row red.
/// Reads `meridian/armed-rules.md` directly via `policy::armed::parse_artifact`
/// (no Starlark compilation, no scope filtering), fails closed when
/// `meridian/attested` is present with a missing/corrupt artifact, and matches
/// paths ASCII-case-insensitively.
fn refuse_armed_page(root: &fs::WorkspaceRoot, path: &Path) -> Result<(), Box<ErrorBody>> {
    refuse_armed_pages(root, &[path])
}

/// Batch twin of [`refuse_armed_page`]: checks `meridian/attested` once and
/// parses `meridian/armed-rules.md` once for the whole batch.
fn refuse_armed_pages(root: &fs::WorkspaceRoot, paths: &[&Path]) -> Result<(), Box<ErrorBody>> {
    if !crate::armed_disk::once_armed(root) {
        return Ok(());
    }
    let Some(artifact_bytes) = crate::armed_disk::read_artifact(root) else {
        let mut e = ErrorBody::new(ErrorCode::BindingBreak);
        e.path = paths.first().map(|p| (*p).clone());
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
            e.path = paths.first().map(|p| (*p).clone());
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
        e.path = paths.first().map(|p| (*p).clone());
        e.message = Some(
            "refused: this workspace is armed (`meridian/attested` is present) but \
             `meridian/armed-rules.md` attests zero rows (disarmed without attestation); failing \
             closed. Nothing was written"
                .to_string(),
        );
        return Err(Box::new(e));
    }
    for path in paths {
        if parsed
            .rows()
            .iter()
            .any(|row| row.page().eq_ignore_ascii_case(&path.0))
        {
            let mut e = ErrorBody::new(ErrorCode::BindingBreak);
            e.path = Some((*path).clone());
            e.message = Some(format!(
                "refused: {} is a rule page armed on this desk, and a peer's bytes under it would \
                 break its attestation. Nothing was written, and a resend meets the same refusal: \
                 the page reaches this desk through git and is re-armed here",
                path.0
            ));
            return Err(Box::new(e));
        }
    }
    Ok(())
}

/// The live file still holds the bytes the premise was judged on.
fn still_at_premise(
    root: &fs::WorkspaceRoot,
    path: &Path,
    loaded: &model::Document,
) -> Result<(), Box<ErrorBody>> {
    let live = read_live_bytes(root, path).map_err(|e| with_path(e, path))?;
    if live.as_deref() == Some(loaded.raw.as_bytes()) {
        return Ok(());
    }
    let actual = NodeRev(load_doc(root, path)?.root.node_rev.0);
    Err(cas_mismatch_at(
        path,
        &NodeRev(loaded.root.node_rev.0.clone()),
        &actual,
    ))
}

fn cas_mismatch_at(path: &Path, expected: &NodeRev, actual: &NodeRev) -> Box<ErrorBody> {
    let mut e = cas_mismatch(expected, actual);
    e.path = Some(path.clone());
    e
}

fn with_path(mut err: Box<ErrorBody>, path: &Path) -> Box<ErrorBody> {
    if err.path.is_none() {
        err.path = Some(path.clone());
    }
    err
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
            assert_eq!(refused.path, Some(Path("card.md".into())));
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

    fn arm_rule_page(root: &fs::WorkspaceRoot) {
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
            &policy::armed::ArmRoot::workspace(),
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

    /// PR #603 P2: a rule page armed between the off-lock check and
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
        before_commit_lock(move || arm_rule_page(&arm_root));

        let refused = replicate(&root, None, &req, None, None)
            .expect_err("page armed before lock must refuse binding_break");
        assert_eq!(refused.code, ErrorCode::BindingBreak);
        assert_eq!(refused.path, Some(Path(RULE_PAGE.into())));
        assert_eq!(std::fs::read_to_string(&page).expect("read"), RULE_BODY);
    }

    /// Under `.meridian/write.lock`, `refuse_armed_pages` runs BEFORE premise
    /// re-verification and BEFORE the first rename: if member 0 drifts AND
    /// member 1 is armed in the race window, the refusal is `binding_break`
    /// naming member 1, and nothing lands.
    #[test]
    fn armed_page_between_precheck_and_lock_refuses_batch_before_premise_and_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let card = dir.path().join("card.md");
        let page = dir.path().join(RULE_PAGE);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("dir");
        std::fs::write(&card, HERE).expect("seed card");
        std::fs::write(&page, RULE_BODY).expect("seed rule");

        let moved_rule = format!("{RULE_BODY}\nmore from peer\n");
        let req = ReplicateBatchArgs {
            files: vec![
                ReplicateFileArgs {
                    path: Path("card.md".into()),
                    body: PEER.to_owned(),
                    rev: rev(PEER),
                    if_file_rev: Some(rev(HERE)),
                    if_absent: false,
                },
                ReplicateFileArgs {
                    path: Path(RULE_PAGE.into()),
                    body: moved_rule.clone(),
                    rev: rev(&moved_rule),
                    if_file_rev: Some(rev(RULE_BODY)),
                    if_absent: false,
                },
            ],
            actor: None,
            now: None,
        };
        let arm_root = root.clone();
        let edited_card = card.clone();
        before_commit_lock(move || {
            // Both drift member 0 AND arm member 1 in the lock race window.
            std::fs::write(&edited_card, EDIT).expect("edit card");
            arm_rule_page(&arm_root);
        });

        let refused = replicate_batch(&root, None, &req, None, None)
            .expect_err("armed check must run before premise re-verify and rename");
        assert_eq!(refused.code, ErrorCode::BindingBreak);
        assert_eq!(refused.path, Some(Path(RULE_PAGE.into())));
        assert_eq!(std::fs::read_to_string(&card).expect("read card"), EDIT);
        assert_eq!(
            std::fs::read_to_string(&page).expect("read rule"),
            RULE_BODY
        );
    }

    /// A premise drift on member 1 between off-lock load and lock acquisition
    /// refuses `cas_mismatch` BEFORE the first rename (member 0 stays untouched),
    /// carries `error.files` for ALL members in request order, and leaves no
    /// temp files behind.
    #[test]
    fn batch_premise_drift_between_load_and_lock_reports_all_members_and_lands_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let card0 = dir.path().join("card0.md");
        let card1 = dir.path().join("card1.md");
        std::fs::write(&card0, HERE).expect("seed 0");
        std::fs::write(&card1, HERE).expect("seed 1");

        let req = ReplicateBatchArgs {
            files: vec![
                ReplicateFileArgs {
                    path: Path("card0.md".into()),
                    body: PEER.to_owned(),
                    rev: rev(PEER),
                    if_file_rev: Some(rev(HERE)),
                    if_absent: false,
                },
                ReplicateFileArgs {
                    path: Path("card1.md".into()),
                    body: PEER.to_owned(),
                    rev: rev(PEER),
                    if_file_rev: Some(rev(HERE)),
                    if_absent: false,
                },
            ],
            actor: None,
            now: None,
        };
        let edited = card1.clone();
        before_commit_lock(move || std::fs::write(&edited, EDIT).expect("edit 1"));

        let refused = replicate_batch(&root, None, &req, None, None)
            .expect_err("drifted member 1 must refuse before any rename");
        assert_eq!(refused.code, ErrorCode::CasMismatch);
        assert_eq!(refused.path, Some(Path("card1.md".into())));
        assert_eq!(refused.expected, Some(rev(HERE)));
        assert_eq!(refused.actual, Some(rev(EDIT)));
        let members = refused.files.expect("error.files for all members");
        assert_eq!(members.len(), 2);
        assert_eq!(
            members[0],
            CasMemberState {
                path: Path("card0.md".into()),
                expected: rev(HERE),
                actual: Some(rev(HERE)),
            }
        );
        assert_eq!(
            members[1],
            CasMemberState {
                path: Path("card1.md".into()),
                expected: rev(HERE),
                actual: Some(rev(EDIT)),
            }
        );
        assert_eq!(
            std::fs::read_to_string(&card0).expect("read 0"),
            HERE,
            "member 0 must not have been renamed"
        );
        assert_eq!(std::fs::read_to_string(&card1).expect("read 1"), EDIT);
        let left = std::fs::read_dir(dir.path())
            .expect("list")
            .filter(|entry| {
                let name = entry.as_ref().expect("entry").file_name();
                name.to_string_lossy().contains("tmp")
            })
            .count();
        assert_eq!(left, 0, "no temp file stays behind");
    }

    /// Round-1 Row 2: once `meridian/attested` exists, a missing or corrupt
    /// `meridian/armed-rules.md` fails closed (`binding_break`) instead of
    /// letting peer bytes through, and armed-page matching is ASCII
    /// case-insensitive.
    #[test]
    fn armed_artifact_fails_closed_and_matches_case_insensitively() {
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

        // Corrupt artifact -> fail closed.
        std::fs::write(
            dir.path().join(fs::domain::ARMED_RULES_PATH),
            "not valid armed rules",
        )
        .expect("corrupt artifact");
        let corrupt = replicate(&root, None, &args(Some(rev(HERE))), None, None)
            .expect_err("corrupt artifact on once-armed desk must fail closed");
        assert_eq!(corrupt.code, ErrorCode::BindingBreak);

        // Zero-row (disarmed) artifact -> fail closed (ArmedFault::Disarmed).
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

        // Case-insensitive match on armed rule page.
        let page = dir.path().join(RULE_PAGE);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("dir");
        std::fs::write(&page, RULE_BODY).expect("seed rule");
        arm_rule_page(&root);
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

    /// P2 (e45c3899): `.git/meridian/domain.md` and `.meridian/meridian/domain.md`
    /// must NOT bypass `machinery_contained` via the trailing `meridian/domain.md`
    /// exemption.
    #[test]
    fn machinery_domain_config_under_git_or_meridian_refuses_bad_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        for bad in [".git/meridian/domain.md", ".meridian/meridian/domain.md"] {
            let req = ReplicateArgs {
                path: Path(bad.into()),
                body: PEER.to_owned(),
                rev: rev(PEER),
                if_file_rev: None,
                if_absent: true,
                actor: None,
                now: None,
            };
            let refused = replicate(&root, None, &req, None, None)
                .expect_err("nested machinery prefix must refuse bad_path");
            assert_eq!(refused.code, ErrorCode::BadPath, "{bad}");
            assert_eq!(refused.path, Some(Path(bad.into())), "{bad}");
        }
    }

    /// Round-1 Row 2: armed-page matching checks all rows regardless of row
    /// scope (subtree-armed rule pages cannot be overwritten).
    #[test]
    fn armed_page_subtree_scoped_refuses_binding_break() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let page = dir.path().join(RULE_PAGE);
        std::fs::create_dir_all(page.parent().expect("parent")).expect("dir");
        std::fs::write(&page, RULE_BODY).expect("seed rule");

        let index = policy::RuleIndex::discover([policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: RULE_PAGE,
            bytes: RULE_BODY,
        }]);
        let artifact = policy::armed::arm(
            &index,
            &policy::armed::ArmRoot::parse("docs/sub").expect("subtree arm root"),
            [policy::armed::ArmRequest {
                id: policy::RuleId::parse("frozen.guide").expect("id"),
                mode: policy::armed::Mode::Block,
                attested_rev: policy::page_rev(RULE_BODY),
            }],
            &crate::armed_disk::DiskPages::new(&root),
            policy::CheckLimits::default(),
        )
        .expect("arm");
        std::fs::create_dir_all(dir.path().join("meridian")).expect("meridian dir");
        std::fs::write(
            dir.path().join(fs::domain::ARMED_RULES_PATH),
            artifact.render(),
        )
        .expect("artifact");
        std::fs::write(dir.path().join(fs::domain::ATTESTED_MARKER_PATH), "").expect("marker");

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
        let refused = replicate(&root, None, &req, None, None)
            .expect_err("subtree-armed rule page must refuse binding_break");
        assert_eq!(refused.code, ErrorCode::BindingBreak);
        assert_eq!(refused.path, Some(Path(RULE_PAGE.into())));
        assert_eq!(std::fs::read_to_string(&page).expect("read"), RULE_BODY);
    }

    /// Round-1 Row 3: a symlinked parent directory or target file (either
    /// present off-lock or swapped in before `.meridian/write.lock`) must
    /// refuse `bad_path` without writing outside the workspace.
    #[test]
    fn symlinked_parent_dir_refuses_bad_path_without_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("symlink");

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

    /// PR #643 Row 6: the no-op branches of `replicate` and `replicate_batch`
    /// must settle live target bytes into the memo so an outside edit that
    /// already brought disk to the replicated bytes is absorbed and reflected
    /// in the returned `root_before`/`root_after`.
    #[test]
    fn noop_replicate_and_batch_settle_outside_edits_in_memo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(root.0.join("a.md"), HERE).expect("seed a.md");
        std::fs::write(root.0.join("b.md"), HERE).expect("seed b.md");

        let cache = std::sync::Arc::new(std::sync::Mutex::new(fs::DomainCache::new()));
        let root_here = {
            let mut memo = cache.lock().unwrap();
            memo.root(&root).expect("seed memo")
        };

        // Outside edit advances `a.md` to `PEER`; feed is silent (memo still has `HERE`).
        std::fs::write(root.0.join("a.md"), PEER).expect("outside edit a.md");
        let expected_after_a = fs::DomainCache::new().root(&root).expect("live root a");
        assert_ne!(root_here, expected_after_a);

        let observe = || {
            let mut memo = cache.lock().unwrap();
            memo.overlay_root()
        };
        let req = ReplicateArgs {
            path: Path("a.md".into()),
            body: PEER.to_owned(),
            rev: rev(PEER),
            if_file_rev: Some(rev(PEER)),
            if_absent: false,
            actor: None,
            now: None,
        };
        let out = replicate(
            &root,
            None,
            &req,
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
            None,
        )
        .expect("no-op replicate succeeds");
        assert!(out.committed.is_none());
        assert_eq!(
            out.root_after.0, expected_after_a.0,
            "no-op replicate must return settled root after absorbing outside edit"
        );
        assert_eq!(
            cache.lock().unwrap().leaf_digest(FsPath::new("a.md")),
            Some(model::leaf_digest(PEER.as_bytes()))
        );

        // Now outside-edit `b.md` to `PEER` and exercise `replicate_batch` no-op branch.
        std::fs::write(root.0.join("b.md"), PEER).expect("outside edit b.md");
        let expected_after_b = fs::DomainCache::new().root(&root).expect("live root b");
        let batch_req = ReplicateBatchArgs {
            files: vec![
                ReplicateFileArgs {
                    path: Path("a.md".into()),
                    body: PEER.to_owned(),
                    rev: rev(PEER),
                    if_file_rev: Some(rev(PEER)),
                    if_absent: false,
                },
                ReplicateFileArgs {
                    path: Path("b.md".into()),
                    body: PEER.to_owned(),
                    rev: rev(PEER),
                    if_file_rev: Some(rev(PEER)),
                    if_absent: false,
                },
            ],
            actor: None,
            now: None,
        };
        let batch_out = replicate_batch(
            &root,
            None,
            &batch_req,
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
            None,
        )
        .expect("no-op replicate_batch succeeds");
        assert!(batch_out.committed.is_none());
        assert_eq!(
            batch_out.root_after.0, expected_after_b.0,
            "no-op replicate_batch must return settled root after absorbing outside edit"
        );
        assert_eq!(
            cache.lock().unwrap().leaf_digest(FsPath::new("b.md")),
            Some(model::leaf_digest(PEER.as_bytes()))
        );
    }
}
