//! The in-process move door (`docs/move.md` §8–§9): the one composed
//! multi-file write — planned before the write flock and brought current under
//! it, one atomic replace per referring page, the rename last — beside `create` and `remove`, which the
//! preset lane already calls in-process. Never a wire op
//! (`docs/wire-contract.md` §16).
//!
//! The order is the crash law (`move.md` §9): every referring page is
//! rewritten first, the rename of OLD is the last act, so a crash anywhere
//! leaves a tree the same command converges from.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use query::relocate::{self as planner, FileRewrite, LinkCensus, MovePlan, MoveSpec};
use wire::{ErrorBody, ErrorCode, Path};

use crate::relocate_watch::{MoveWatch, VerifySignal};
#[cfg(test)]
use crate::write::referential_files;
use crate::write::{
    acquire_write_lock_within, io_refusal, io_to_wire, path_confined, stored_form_guard_lazy,
};

/// Staging directory under `.meridian/` for move rewrites (`move.md` §8):
/// keeping staged temps out of referring folders prevents a concurrent rename
/// of a referring directory from carrying a temp away, and lets a later run
/// sweep leftovers of a dead process.
const STAGING_DIR: &str = ".meridian/staging";

/// The caller's request, already through the CLI's own admission (`[root:]path`
/// peeled, the §1 path law at exit 2).
#[derive(Debug, Clone)]
pub struct RelocateArgs {
    /// OLD — a file or directory of the root.
    pub old: Path,
    /// NEW — a full path, or the into-form: a trailing `/` lands OLD under it.
    pub new: Path,
    /// Prefixes never written (`--immutable`).
    pub immutable: Vec<String>,
    /// The names this root answers to (declared name, bound alias).
    pub root_names: Vec<String>,
    pub dry: bool,
}

/// The plan, and — after a real run — what the disk reads back.
#[derive(Debug, Clone)]
pub struct RelocateOutcome {
    pub old: String,
    pub new: String,
    pub is_dir: bool,
    pub plan: MovePlan,
    /// Files under OLD that move with it but are not corpus members
    /// (non-markdown, or outside the hash domain): moved, never rewritten toward.
    pub moved_outside_domain: usize,
    /// The census re-read from disk after the write; `None` on a dry run or a
    /// plan the ambiguity class refused.
    pub read_back: Option<LinkCensus>,
    pub applied: bool,
    pub dry: bool,
}

/// Plans made before the door gives up on a corpus that keeps moving in a way
/// a plan cannot absorb (`move.md` §8).
const MAX_MOVE_ATTEMPTS: usize = 4;

/// Changed members read and planned again under the write lock; past it the
/// lock is released and the plan is made again off it.
const MAX_DRIFT_FILES: usize = 64;

/// How long the landing waits for another writer's hold to end.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Directory holding per-move recovery journals under `.meridian/`
/// (`move.md` §9): each `(OLD, NEW)` pair has its own file so unrelated moves
/// never clobber one another's recovery state.
const MOVE_JOURNAL_DIR: &str = ".meridian/move-journal";

static JOURNAL_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Uncommitted pre-commit transition attached to an existing journal entry
/// before `commit_unsynced` runs (`move.md` §9). Committed `(post, minted)`
/// stay untouched until either `sync_journal_after_failure` collapses a
/// confirmed commit or `read_move_journal` observes `live_hex == pending.post`
/// after a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingTransition {
    pre: Option<String>,
    post: String,
    minted: BTreeMap<String, String>,
    retired: BTreeSet<String>,
}

/// Pre-image and post-image BLAKE3 hex digests plus minted ambient
/// `(link_key -> post-move dest path)` pairs recorded for one journaled file.
/// `pending` carries an uncommitted pre-commit upgrade without mutating
/// committed `(post, minted)`; `read_move_journal` collapses it on
/// `live_hex == pending.post`, discards it when `live_hex` matches committed
/// `post` or `pending.pre` (or when `pending` leaves `minted` unchanged), and
/// otherwise fails closed under Option A (`move.md` §9).
/// `legacy_full_path` stays orthogonally true when merging on top of a
/// pre-upgrade journal entry that predated per-entry `minted` maps, so Run 1's
/// full-path links remain protected even when Run 2 records newly minted keys.
/// `retired` holds link keys replaced during an upgrade (e.g. suffix -> full
/// path) so merging prunes the superseded key once committed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JournalEntry {
    pre: String,
    post: String,
    minted: BTreeMap<String, String>,
    legacy_full_path: bool,
    retired: BTreeSet<String>,
    pending: Option<PendingTransition>,
}

fn stage_pending_journal_entry(existing: &mut JournalEntry, incoming: &JournalEntry) {
    existing.pending = Some(PendingTransition {
        pre: Some(incoming.pre.clone()),
        post: incoming.post.clone(),
        minted: incoming.minted.clone(),
        retired: incoming.retired.clone(),
    });
}

fn merge_committed_journal_entry(existing: &mut JournalEntry, incoming: &JournalEntry) {
    existing.post.clone_from(&incoming.post);
    existing.legacy_full_path |= incoming.legacy_full_path;
    for old_key in &incoming.retired {
        existing.minted.remove(old_key);
    }
    for (k, v) in &incoming.minted {
        existing.minted.insert(k.clone(), v.clone());
    }
    existing.pending = None;
}

/// Recorded recovery state for `(old, new)`: each path that may have minted
/// NEW mapped to its pre-image and post-image BLAKE3 digests.
/// - `live == post` -> `confirmed`: definitely committed by this move.
/// - `live == pre`  -> uncommitted (ignored): crash/ENOSPC never landed it.
/// - `live != pre && live != post` -> `edited` (`path -> live_hex`): outside
///   edit between runs; admitted into `resuming_paths` only when the live file
///   carries no remaining ambient link to a moved page that `Ctx::decide` would
///   rewrite or refuse. Storing `live_hex` ensures a second outside edit before
///   `write.lock` fails `*raw_journal` equality and triggers a clean replan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MoveJournal {
    confirmed: BTreeSet<String>,
    edited: BTreeMap<String, String>,
    entries: BTreeMap<String, JournalEntry>,
}

fn leaf_digest_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = model::leaf_digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Deterministic 128-bit FNV-1a hex filename for `(old, new)`. Inside the JSON
/// payload `old` and `new` are verified verbatim so collisions cannot alias.
fn move_journal_filename(old: &str, new: &str) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in old.as_bytes().iter().chain([&0u8]).chain(new.as_bytes()) {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}.json")
}

fn move_journal_rel(old: &str, new: &str) -> String {
    format!("{MOVE_JOURNAL_DIR}/{}", move_journal_filename(old, new))
}

fn is_directory_io_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::IsADirectory {
        return true;
    }
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EISDIR)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn parse_pending_transition(
    journal_rel: &str,
    path: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<PendingTransition>, Box<ErrorBody>> {
    let malformed = || {
        io_refusal(format!(
            "malformed `pending` transition in move recovery journal `{journal_rel}` for \
             `{path}`. Fix or clear `{path}`'s `pending` field in `{journal_rel}` (do not \
             delete the whole journal if sibling entries remain) before retrying."
        ))
    };
    let val = match obj.get("pending") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let p_obj = val.as_object().ok_or_else(malformed)?;
    let pre = match p_obj.get("pre") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or_else(malformed)?.to_owned()),
    };
    let post = p_obj
        .get("post")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(malformed)?
        .to_owned();
    let minted_map = p_obj
        .get("minted")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(malformed)?;
    let mut minted = BTreeMap::new();
    for (k, v) in minted_map {
        minted.insert(k.clone(), v.as_str().ok_or_else(malformed)?.to_owned());
    }
    let retired = match p_obj.get("retired") {
        None | Some(serde_json::Value::Null) => BTreeSet::new(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<BTreeSet<String>>>()
            .ok_or_else(malformed)?,
        Some(_) => return Err(malformed()),
    };
    Ok(Some(PendingTransition {
        pre,
        post,
        minted,
        retired,
    }))
}

/// Resolve `(post, minted, is_confirmed)` for a journal entry whose live bytes
/// differ from `pre_hex`, applying fail-closed Option A when an outside edit
/// collides with an uncollapsed `pending` transition that alters `minted`
/// (`move.md` §9).
fn resolve_pending_state(
    journal_rel: &str,
    path: &str,
    live_hex: &str,
    post_hex: &str,
    mut minted: BTreeMap<String, String>,
    pending: Option<PendingTransition>,
) -> Result<(String, BTreeMap<String, String>, bool), Box<ErrorBody>> {
    let Some(pending) = pending else {
        let confirmed = live_hex == post_hex;
        return Ok((post_hex.to_owned(), minted, confirmed));
    };
    if live_hex == pending.post {
        for old_key in &pending.retired {
            minted.remove(old_key);
        }
        for (k, v) in pending.minted {
            minted.insert(k, v);
        }
        return Ok((pending.post, minted, true));
    }
    if live_hex == post_hex || pending.pre.as_deref() == Some(live_hex) {
        return Ok((post_hex.to_owned(), minted, live_hex == post_hex));
    }
    let mut after_minted = minted.clone();
    for old_key in &pending.retired {
        after_minted.remove(old_key);
    }
    for (k, v) in &pending.minted {
        after_minted.insert(k.clone(), v.clone());
    }
    if after_minted == minted {
        return Ok((post_hex.to_owned(), minted, false));
    }
    let pending_keys: Vec<&str> = pending.minted.keys().map(String::as_str).collect();
    let retired_keys: Vec<&str> = pending.retired.iter().map(String::as_str).collect();
    Err(io_refusal(format!(
        "ambiguous move recovery journal `{journal_rel}` for `{path}`: an uncollapsed pending \
         transition (minted={pending_keys:?}, retired={retired_keys:?}) collided with an outside \
         edit before retry. Inspect links in `{path}` and resolve its entry in `{journal_rel}` \
         (do not delete the whole journal if sibling entries remain) before retrying."
    )))
}

/// Read the recorded resuming state for `(old, new)` without blocking on FIFOs
/// or following symlinks anywhere below `root`. Returns empty when absent,
/// malformed, or when OLD no longer exists. Recovery never depends on OLD's
/// POSIX inode (so atomic edits or OLD self-rewrites never invalidate an active
/// journal) and never invalidates on occupied NEW (`Operands::check` refuses
/// occupied NEW until cleared). Propagates non-absence I/O errors (`EACCES`,
/// `EIO`, `EISDIR`) on the journal file itself; skips `EISDIR` on entry paths.
fn read_move_journal(
    root: &fs::WorkspaceRoot,
    old: &str,
    new: &str,
    old_abs: &FsPath,
) -> Result<MoveJournal, Box<ErrorBody>> {
    match std::fs::symlink_metadata(old_abs) {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(MoveJournal::default());
        }
        Err(e) => return Err(io_to_wire(&e)),
    }
    let rel = move_journal_rel(old, new);
    let Some(bytes) =
        fs::read_member_nofollow(&root.0, FsPath::new(&rel)).map_err(|e| io_to_wire(&e))?
    else {
        return Ok(MoveJournal::default());
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(MoveJournal::default());
    };
    if val.get("old").and_then(serde_json::Value::as_str) != Some(old)
        || val.get("new").and_then(serde_json::Value::as_str) != Some(new)
    {
        return Ok(MoveJournal::default());
    }
    let Some(entries) = val.get("entries").and_then(serde_json::Value::as_object) else {
        return Ok(MoveJournal::default());
    };
    let mut journal = MoveJournal::default();
    for (path, entry_val) in entries {
        let Some(obj) = entry_val.as_object() else {
            continue;
        };
        let (Some(pre_hex), Some(post_hex)) = (
            obj.get("pre").and_then(serde_json::Value::as_str),
            obj.get("post").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let (minted, legacy_full_path) = match obj.get("minted") {
            None => (BTreeMap::new(), true),
            Some(serde_json::Value::Object(map)) => {
                let mut parsed = BTreeMap::new();
                for (k, v) in map {
                    if let Some(dest) = v.as_str() {
                        parsed.insert(k.clone(), dest.to_owned());
                    }
                }
                let legacy = obj
                    .get("legacy_full_path")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                (parsed, legacy)
            }
            Some(_) => continue,
        };
        let pending = parse_pending_transition(&rel, path, obj)?;
        let live = match fs::read_member_nofollow(&root.0, FsPath::new(path)) {
            Ok(Some(live)) => live,
            Ok(None) => continue,
            Err(e) if is_directory_io_error(&e) => continue,
            Err(e) => return Err(io_to_wire(&e)),
        };
        let live_hex = leaf_digest_hex(&live);
        if live_hex == pre_hex {
            continue;
        }
        let (post, minted, is_confirmed) =
            resolve_pending_state(&rel, path, &live_hex, post_hex, minted, pending)?;
        let rec = JournalEntry {
            pre: pre_hex.to_owned(),
            post,
            minted,
            legacy_full_path,
            retired: BTreeSet::new(),
            pending: None,
        };
        if is_confirmed {
            journal.confirmed.insert(path.clone());
        } else {
            journal.edited.insert(path.clone(), live_hex);
        }
        journal.entries.insert(path.clone(), rec);
    }
    Ok(journal)
}

/// Resolve the map of admitted resuming files (`path -> minted map`) for this
/// attempt: every `confirmed` path (`live == post`) plus any `edited` path
/// (`live != pre && live != post`) carrying no remaining unrewritten ambient
/// link (or `.canvas` `file` node) targeting a moved page.
fn resolve_resuming_minted(
    journal: &MoveJournal,
    index: &model::CorpusIndex,
    docs: &model::Docs,
    canvases: &planner::Canvases,
    spec: &MoveSpec,
) -> BTreeMap<String, planner::ResumingMinted> {
    let to_resuming = |e: &JournalEntry| planner::ResumingMinted {
        minted: e.minted.clone(),
        legacy_full_path: e.legacy_full_path,
    };
    let mut resuming = BTreeMap::new();
    for path in &journal.confirmed {
        if let Some(entry) = journal.entries.get(path) {
            resuming.insert(path.clone(), to_resuming(entry));
        }
    }
    if !journal.edited.is_empty() {
        let edited_minted: BTreeMap<String, planner::ResumingMinted> = journal
            .edited
            .keys()
            .filter_map(|p| journal.entries.get(p).map(|e| (p.clone(), to_resuming(e))))
            .collect();
        for path in planner::resolve_edited_resuming(index, docs, canvases, spec, &edited_minted) {
            if let Some(entry) = journal.entries.get(&path) {
                resuming.insert(path, to_resuming(entry));
            }
        }
    }
    resuming
}

/// Ensure a path segment under `root` is a real (non-symlink) directory,
/// creating it if absent (and syncing its parent directory on creation).
/// Refuses symlinks, FIFOs, and regular files.
fn ensure_real_dir(path: &FsPath, kind: &str) -> Result<(), Box<ErrorBody>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(io_refusal(format!(
            "{kind} directory {} is not a real directory",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let created = match std::fs::create_dir(path) {
                Ok(()) => true,
                Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(ce) => return Err(io_to_wire(&ce)),
            };
            let meta = std::fs::symlink_metadata(path).map_err(|e| io_to_wire(&e))?;
            if !meta.file_type().is_dir() {
                return Err(io_refusal(format!(
                    "{kind} directory {} is not a real directory",
                    path.display()
                )));
            }
            if created && let Some(parent) = path.parent() {
                fs::honest_sync_path(parent).map_err(|e| io_to_wire(&e))?;
            }
            Ok(())
        }
        Err(e) => Err(io_to_wire(&e)),
    }
}

fn journal_entry_to_json(v: &JournalEntry) -> serde_json::Value {
    let mut rec = serde_json::Map::new();
    rec.insert("pre".to_owned(), serde_json::Value::String(v.pre.clone()));
    rec.insert("post".to_owned(), serde_json::Value::String(v.post.clone()));
    if !v.legacy_full_path || !v.minted.is_empty() {
        let m: serde_json::Map<String, serde_json::Value> = v
            .minted
            .iter()
            .map(|(mk, mv)| (mk.clone(), serde_json::Value::String(mv.clone())))
            .collect();
        rec.insert("minted".to_owned(), serde_json::Value::Object(m));
    }
    if v.legacy_full_path {
        rec.insert("legacy_full_path".to_owned(), serde_json::Value::Bool(true));
    }
    if let Some(pending) = &v.pending {
        let mut p_obj = serde_json::Map::new();
        if let Some(pre) = &pending.pre {
            p_obj.insert("pre".to_owned(), serde_json::Value::String(pre.clone()));
        }
        p_obj.insert(
            "post".to_owned(),
            serde_json::Value::String(pending.post.clone()),
        );
        let pm: serde_json::Map<String, serde_json::Value> = pending
            .minted
            .iter()
            .map(|(mk, mv)| (mk.clone(), serde_json::Value::String(mv.clone())))
            .collect();
        p_obj.insert("minted".to_owned(), serde_json::Value::Object(pm));
        if !pending.retired.is_empty() {
            p_obj.insert(
                "retired".to_owned(),
                serde_json::Value::Array(
                    pending
                        .retired
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            );
        }
        rec.insert("pending".to_owned(), serde_json::Value::Object(p_obj));
    }
    serde_json::Value::Object(rec)
}

/// Durably persist the per-move journal entry via a unique temp file +
/// `fs::honest_sync` + atomic `rename(2)` + directory sync, never opening or
/// following a symlink/FIFO at the destination path.
fn write_move_journal(
    root: &fs::WorkspaceRoot,
    old: &str,
    new: &str,
    entries: &BTreeMap<String, JournalEntry>,
    stranded_tmp: Option<&str>,
) -> Result<(), Box<ErrorBody>> {
    let meridian_dir = root.0.join(".meridian");
    ensure_real_dir(&meridian_dir, "move journal")?;
    let journal_dir = root.0.join(MOVE_JOURNAL_DIR);
    ensure_real_dir(&journal_dir, "move journal")?;

    let entries_json: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(k, v)| (k.clone(), journal_entry_to_json(v)))
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("old".to_owned(), serde_json::Value::String(old.to_owned()));
    obj.insert("new".to_owned(), serde_json::Value::String(new.to_owned()));
    obj.insert(
        "entries".to_owned(),
        serde_json::Value::Object(entries_json),
    );
    if let Some(tmp) = stranded_tmp {
        obj.insert(
            "stranded_tmp".to_owned(),
            serde_json::Value::String(tmp.to_owned()),
        );
    }
    let body = serde_json::Value::Object(obj).to_string();

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = JOURNAL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = journal_dir.join(format!(".tmp.{pid}.{nanos}.{seq}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(&tmp).map_err(|e| io_to_wire(&e))?;
    if let Err(e) = file
        .write_all(body.as_bytes())
        .and_then(|()| fs::honest_sync(&file))
    {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(io_to_wire(&e));
    }
    drop(file);

    let dest = journal_dir.join(move_journal_filename(old, new));
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_to_wire(&e));
    }
    fs::honest_sync_path(&journal_dir).map_err(|e| io_to_wire(&e))
}

fn clear_move_journal(root: &fs::WorkspaceRoot, old: &str, new: &str) {
    let meridian_dir = root.0.join(".meridian");
    if !std::fs::symlink_metadata(&meridian_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let journal_dir = root.0.join(MOVE_JOURNAL_DIR);
    if !std::fs::symlink_metadata(&journal_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let dest = journal_dir.join(move_journal_filename(old, new));
    let _ = std::fs::remove_file(&dest);
    let _ = fs::honest_sync_path(&journal_dir);
    let _ = std::fs::remove_dir(&journal_dir);
}

/// Prune abandoned journal entries whose OLD no longer exists on disk (and has
/// no stranded two-step case-rename temp). Never prunes while `old_alive` —
/// even when NEW is occupied by an intruder (`taken_while_landing` or
/// intruder-stranded case-only rename). Runs under `write.lock` in `mrd move`,
/// `mrd remove`, and `mrd create`, reading every entry non-blocking and without
/// following symlinks; O(1) stat no-op when `.meridian/move-journal` is absent.
pub(crate) fn prune_stale_move_journals(root: &fs::WorkspaceRoot) {
    let meridian_dir = root.0.join(".meridian");
    if !std::fs::symlink_metadata(&meridian_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let journal_dir = root.0.join(MOVE_JOURNAL_DIR);
    if !std::fs::symlink_metadata(&journal_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&journal_dir) else {
        return;
    };
    let mut removed_any = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !FsPath::new(name_str)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let rel = format!("{MOVE_JOURNAL_DIR}/{name_str}");
        let Ok(Some(bytes)) = fs::read_member_nofollow(&root.0, FsPath::new(&rel)) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(old) = val.get("old").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let old_abs = root.0.join(old);
        let old_present = match std::fs::symlink_metadata(&old_abs) {
            Ok(_) => !matches!(
                inspect_old_spelling(root, old),
                Ok(OldSpelling::Respelled { .. } | OldSpelling::OutsideRoot)
            ),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                false
            }
            Err(_) => true,
        };
        let stranded_alive = val
            .get("stranded_tmp")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| {
                !matches!(
                    std::fs::symlink_metadata(root.0.join(t)),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        )
                )
            });
        if !old_present && !stranded_alive {
            let _ = std::fs::remove_file(entry.path());
            removed_any = true;
        }
    }
    if removed_any {
        let _ = fs::honest_sync_path(&journal_dir);
    }
    let _ = std::fs::remove_dir(&journal_dir);
}

fn sync_journal_after_failure(
    root: &fs::WorkspaceRoot,
    ops: &Operands,
    prior: &BTreeMap<String, JournalEntry>,
    surviving_new: &BTreeMap<String, JournalEntry>,
    stranded_tmp: Option<&str>,
) {
    let mut remaining = prior.clone();
    for (path, rec) in surviving_new {
        remaining
            .entry(path.clone())
            .and_modify(|existing| merge_committed_journal_entry(existing, rec))
            .or_insert_with(|| rec.clone());
    }
    if remaining.is_empty() {
        clear_move_journal(root, &ops.old, &ops.new);
    } else {
        let _ = write_move_journal(root, &ops.old, &ops.new, &remaining, stranded_tmp);
    }
}

/// Every ambient `(model::link_key(&r.new) -> post-move dest path)` pair this
/// file's plan mints for a moved page (`r.ambient && r.minted_dest.is_some()`),
/// plus the set of `model::link_key(&r.old)` keys superseded by those rewrites
/// (so merging a suffix->full-path upgrade removes the retired suffix key).
fn file_minted_links(file: &FileRewrite) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let mut out = BTreeMap::new();
    let mut retired = BTreeSet::new();
    for r in &file.links {
        if r.ambient
            && let Some(dest) = &r.minted_dest
        {
            let new_key = model::link_key(&r.new);
            let old_key = model::link_key(&r.old);
            if old_key != new_key {
                retired.insert(old_key);
            }
            out.insert(new_key, dest.clone());
        }
    }
    for k in out.keys() {
        retired.remove(k);
    }
    (out, retired)
}

/// Move OLD to NEW and rewrite every reference the plan names.
///
/// # Errors
/// `bad_path` (an unconfined spelling, NEW occupied or inside OLD, OLD and NEW
/// equal, OLD or NEW under an immutable prefix), `file_not_found` (OLD absent),
/// `workspace_busy` (another writer kept the flock, or the corpus kept moving
/// under the plan), `bad_request` (a rewrite would land an agent-plane
/// address), or an I/O failure. A plan the ambiguity class refuses is returned
/// as an outcome with `applied: false` and the pairs in `plan.ambiguous` — the
/// plan IS the refusal's payload; the door writes nothing for it.
pub fn relocate(
    root: &fs::WorkspaceRoot,
    args: &RelocateArgs,
) -> Result<RelocateOutcome, Box<ErrorBody>> {
    relocate_inner(root, args, &mut |_| {})
}

/// The moments another writer can land in, which the tests stand at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// A plan is made off the lock, immediately before rewrites are staged.
    BeforeStage,
    /// A plan is made and staged; the write lock is not taken yet.
    Planned,
    /// Under the lock, the plan is current and nothing has landed.
    Landing,
    /// The pre-commit move journal has been written; no file has committed yet.
    JournalWritten,
    /// Every rewrite has landed; OLD is about to be renamed.
    Renaming,
    /// OLD is at NEW; the read-back has not run.
    Renamed,
    /// The write lock has been released; the census has not run yet.
    Released,
}

/// [`relocate`], calling `at` at every [`Step`].
fn relocate_inner(
    root: &fs::WorkspaceRoot,
    args: &RelocateArgs,
    at: &mut dyn FnMut(Step),
) -> Result<RelocateOutcome, Box<ErrorBody>> {
    relocate_inner_observed(root, args, at, None)
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Default)]
struct VerifyObservation {
    sweeps_under_lock: u64,
    member_stats_under_lock: u64,
}

#[allow(clippy::too_many_lines)]
fn relocate_inner_observed(
    root: &fs::WorkspaceRoot,
    args: &RelocateArgs,
    at: &mut dyn FnMut(Step),
    mut obs: Option<&mut VerifyObservation>,
) -> Result<RelocateOutcome, Box<ErrorBody>> {
    let ops = Operands::admit(root, args)?;
    let mut spec = MoveSpec {
        old: ops.old.clone(),
        new: ops.new.clone(),
        is_dir: ops.is_dir,
        immutable: ops.immutable.clone(),
        root_names: args.root_names.clone(),
        resuming_minted: BTreeMap::new(),
    };
    if args.dry {
        let dry_journal = read_move_journal(root, &ops.old, &ops.new, &ops.old_abs)?;
        let mut world = World::new();
        let (fold, moves) = world.moves(root)?;
        if !moves.is_empty() {
            world.absorb(root, &fold, &moves)?;
        }
        let canvases = world.canvases(root)?;
        spec.resuming_minted = resolve_resuming_minted(
            &dry_journal,
            &world.at.index,
            &world.at.docs,
            &canvases,
            &spec,
        );
        let plan = planner::plan(&world.at.index, &world.at.docs, &canvases, &spec);
        check_renames_in_domain(root, &ops, &plan.renames)?;
        return ops.unapplied(plan, true);
    }

    let staging_dir = root.0.join(STAGING_DIR);
    if std::fs::symlink_metadata(root.0.join(".meridian")).is_ok_and(|m| m.file_type().is_dir())
        && std::fs::symlink_metadata(&staging_dir).is_ok_and(|m| m.file_type().is_dir())
    {
        fs::sweep_dead_staged_temps(&staging_dir);
    }

    let watch_phase = timing::phase("move.watch");
    let mut watch = MoveWatch::start(root, MAX_DRIFT_FILES);
    watch_phase.stop();

    let mut world = World::new();
    let mut last_discard: Option<String> = None;
    for attempt in 0..MAX_MOVE_ATTEMPTS {
        let raw_journal = read_move_journal(root, &ops.old, &ops.new, &ops.old_abs)?;
        world.settle(root, watch.as_mut())?;
        let canvases = world.canvases(root)?;
        spec.resuming_minted = resolve_resuming_minted(
            &raw_journal,
            &world.at.index,
            &world.at.docs,
            &canvases,
            &spec,
        );
        let planning = timing::phase("move.plan");
        let mut prepared = planner::prepare(&world.at.index, &world.at.docs, &canvases, &spec);
        check_renames_in_domain(root, &ops, &prepared.plan.renames)?;
        if !prepared.plan.ambiguous.is_empty() {
            return ops.unapplied(prepared.plan, false);
        }
        at(Step::BeforeStage);
        let staged = match Staged::of(
            root,
            &staging_dir,
            &prepared.plan,
            &world.at.docs,
            &canvases,
        ) {
            Ok(staged) => staged,
            Err(StageError::Vanished(path)) => {
                planning.stop();
                // If OLD itself vanished, report OLD's FileNotFound; otherwise
                // a referring page or directory moved off-lock — replan.
                metadata_of(&ops.old, &ops.old_abs)?;
                let reason = format!("referrer {path} moved or vanished during staging");
                timing::say!(
                    "move: replan attempt {}/{} ({reason})",
                    attempt + 1,
                    MAX_MOVE_ATTEMPTS
                );
                last_discard = Some(reason);
                continue;
            }
            Err(StageError::Wire(err)) => return Err(err),
        };
        planning.stop();
        at(Step::Planned);

        let flock = acquire_write_lock_within(root, LOCK_WAIT)?;
        let sweeps_before = world.cache.sweeps();
        let stats_before = world.cache.member_stats();
        let case_only = ops.check(root)?;
        let plan = (&mut prepared, &canvases);
        let is_last_attempt = attempt + 1 == MAX_MOVE_ATTEMPTS;
        let outcome = land(
            root,
            &staging_dir,
            &ops,
            &spec,
            &raw_journal,
            &mut world,
            watch.as_mut(),
            is_last_attempt,
            plan,
            staged,
            case_only,
            at,
        )?;
        if let Some(o) = obs.as_deref_mut() {
            o.sweeps_under_lock += world.cache.sweeps().saturating_sub(sweeps_before);
            o.member_stats_under_lock += world.cache.member_stats().saturating_sub(stats_before);
        }
        drop(flock);
        let landed = match outcome {
            LandOutcome::Landed(landed) => landed,
            LandOutcome::Replan(reason) => {
                timing::say!(
                    "move: replan attempt {}/{} ({reason})",
                    attempt + 1,
                    MAX_MOVE_ATTEMPTS
                );
                last_discard = Some(reason);
                continue;
            }
        };
        at(Step::Released);

        let census = timing::phase("move.census");
        // A plan the lock found current is the receipt; one it brought current
        // is made again whole, over the corpus the lock saw.
        let plan = if landed.current {
            prepared.plan
        } else {
            planner::plan(&world.at.index, &world.at.docs, &canvases, &spec)
        };
        let read_back = landed.read.census(&world.at, &ops, &plan);
        census.stop();
        return Ok(RelocateOutcome {
            old: ops.old,
            new: ops.new,
            is_dir: ops.is_dir,
            moved_outside_domain: landed.on_disk.saturating_sub(plan.renames.len()),
            plan,
            read_back: Some(read_back),
            applied: true,
            dry: false,
        });
    }

    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
    let detail = last_discard.map_or_else(String::new, |r| format!(" ({r})"));
    busy.message = Some(format!(
        "the corpus kept moving across {MAX_MOVE_ATTEMPTS} plans of this move{detail} — \
         transient, retry. Nothing was moved."
    ));
    Err(Box::new(busy))
}

/// OLD and NEW as the door resolved them.
struct Operands {
    old: String,
    new: String,
    is_dir: bool,
    old_abs: PathBuf,
    new_abs: PathBuf,
    immutable: Vec<String>,
}

impl Operands {
    /// Resolve the into-form and refuse every path-level case (`move.md` §2).
    fn admit(root: &fs::WorkspaceRoot, args: &RelocateArgs) -> Result<Self, Box<ErrorBody>> {
        let old = args.old.0.trim_end_matches('/').to_owned();
        let into = args.new.0.ends_with('/');
        let new_spelled = args.new.0.trim_end_matches('/').to_owned();
        path_confined(root, &Path(old.clone()))?;
        path_confined(root, &Path(new_spelled.clone()))?;
        check_machinery_floor("OLD", &old)?;

        let old_abs = root.0.join(&old);
        let old_meta = metadata_of(&old, &old_abs)?;
        let is_dir = old_meta.file_type().is_dir();
        check_old_spelling(root, &old)?;

        let new_spelled_abs = root.0.join(&new_spelled);
        let same_case_entry = std::fs::symlink_metadata(&new_spelled_abs)
            .is_ok_and(|m| is_case_only_rename(&old_abs, &new_spelled_abs, &old_meta, &m));
        let new = if into || (!same_case_entry && new_spelled_abs.is_dir()) {
            let base = old.rsplit('/').next().unwrap_or(&old);
            format!("{new_spelled}/{base}")
        } else {
            new_spelled
        };
        check_machinery_floor("NEW", &new)?;
        if new == old {
            return Err(bad_path(
                &new,
                format!("{old} and {new} are the same path. Nothing was moved."),
            ));
        }
        if is_dir && planner::under_prefix(&old, &new) {
            return Err(bad_path(
                &new,
                format!(
                    "{new} lies inside {old} — a directory cannot move into itself. Nothing was \
                     moved."
                ),
            ));
        }
        let new_abs = root.0.join(&new);
        let immutable: Vec<String> = args
            .immutable
            .iter()
            .map(|p| p.trim_end_matches('/').to_owned())
            .collect();
        let ops = Operands {
            old,
            new,
            is_dir,
            old_abs,
            new_abs,
            immutable,
        };
        for prefix in &ops.immutable {
            for (which, path) in [("OLD", &ops.old), ("NEW", &ops.new)] {
                if planner::under_prefix(prefix, path) {
                    return Err(bad_path(
                        path,
                        format!(
                            "{which} {path} lies under the immutable prefix {prefix} — a move \
                             into, out of, or across a frozen tree is a write to it. Nothing was \
                             moved."
                        ),
                    ));
                }
            }
        }
        let _ = ops.check(root)?;
        Ok(ops)
    }

    /// The operand facts another writer can change: OLD is still what it was
    /// (and still reached at its on-disk spelling with no symlinked ancestor),
    /// NEW is still free (or a case-only rename of OLD on a case-insensitive
    /// disk), and NEW's deepest existing ancestor neither lies inside OLD nor
    /// on another filesystem. Asked again under the write lock. Returns `true`
    /// when this move is a case-only rename of OLD's leaf.
    fn check(&self, root: &fs::WorkspaceRoot) -> Result<bool, Box<ErrorBody>> {
        let old_meta = metadata_of(&self.old, &self.old_abs)?;
        if old_meta.file_type().is_dir() != self.is_dir {
            return Err(bad_path(
                &self.old,
                format!(
                    "{} stopped being a {} while the move was planned. Nothing was moved.",
                    self.old,
                    if self.is_dir { "directory" } else { "file" }
                ),
            ));
        }
        check_old_spelling(root, &self.old)?;
        check_new_ancestor_casing(root, &self.new)?;
        let case_only = match std::fs::symlink_metadata(&self.new_abs) {
            Ok(new_meta)
                if is_case_only_rename(&self.old_abs, &self.new_abs, &old_meta, &new_meta) =>
            {
                true
            }
            Ok(_) => {
                return Err(bad_path(
                    &self.new,
                    format!(
                        "{} is occupied — the destination of a move must not exist. Nothing was \
                         moved.",
                        self.new
                    ),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(bad_path(
                    &self.new,
                    format!(
                        "{} lies below a file — only a directory can hold it. Nothing was moved.",
                        self.new
                    ),
                ));
            }
            Err(e) => return Err(io_to_wire(&e)),
        };
        self.check_rename_target(root, &old_meta)?;
        Ok(case_only)
    }

    /// Refuse a rename that can never succeed or would escape confinement
    /// before any page is written: NEW resolving outside the workspace root,
    /// into an engine machinery directory or an `--immutable` prefix, inside
    /// canonical OLD through a symlinked directory (`EINVAL`), below a broken
    /// symlink parent, or on another filesystem (`EXDEV`).
    fn check_rename_target(
        &self,
        root: &fs::WorkspaceRoot,
        old_meta: &std::fs::Metadata,
    ) -> Result<(), Box<ErrorBody>> {
        let Some(mut cur) = self.new_abs.parent().map(FsPath::to_path_buf) else {
            return Ok(());
        };
        let mut missing_tail = Vec::new();
        let canon_dest = loop {
            match std::fs::symlink_metadata(&cur) {
                Ok(_) => match cur.canonicalize() {
                    Ok(canon) => break canon,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(bad_path(
                            &self.new,
                            format!(
                                "{} lies below a broken symlink — its directory cannot be made. \
                                 Nothing was moved.",
                                self.new
                            ),
                        ));
                    }
                    Err(e) => return Err(io_to_wire(&e)),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Some(seg) = cur.file_name() {
                        missing_tail.push(seg.to_os_string());
                    }
                    let Some(parent) = cur.parent() else {
                        return Ok(());
                    };
                    cur = parent.to_path_buf();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
                    return Err(bad_path(
                        &self.new,
                        format!(
                            "{} lies below a file — only a directory can hold it. Nothing was \
                             moved.",
                            self.new
                        ),
                    ));
                }
                Err(e) => return Err(io_to_wire(&e)),
            }
        };
        self.check_canonical_destination(root, &canon_dest, &missing_tail)?;
        if self.is_dir {
            let canon_old = self.old_abs.canonicalize().map_err(|e| io_to_wire(&e))?;
            let inside_by_path = canon_dest.starts_with(&canon_old);
            #[cfg(unix)]
            let inside_by_inode = !inside_by_path
                && canon_dest
                    .ancestors()
                    .any(|anc| std::fs::metadata(anc).is_ok_and(|m| same_inode(&m, old_meta)));
            #[cfg(not(unix))]
            let inside_by_inode = false;
            if inside_by_path || inside_by_inode {
                return Err(bad_path(
                    &self.new,
                    format!(
                        "{} lies inside {} — a directory cannot move into itself. Nothing was \
                         moved.",
                        self.new, self.old
                    ),
                ));
            }
        }
        check_same_device(&self.old, &self.new, &self.old_abs, old_meta, &canon_dest)
    }

    /// Enforce root confinement, the machinery floor, and `--immutable`
    /// prefixes on the canonical destination of NEW (after symlinked parents
    /// are resolved and missing trailing segments + leaf are re-attached).
    fn check_canonical_destination(
        &self,
        root: &fs::WorkspaceRoot,
        canon_dest: &FsPath,
        missing_tail: &[std::ffi::OsString],
    ) -> Result<(), Box<ErrorBody>> {
        let root_canon = root.0.canonicalize().map_err(|e| io_to_wire(&e))?;
        let Ok(rel_parent) = canon_dest.strip_prefix(&root_canon) else {
            return Err(bad_path(
                &self.new,
                format!(
                    "{} resolves outside this workspace — a move must stay inside one root. \
                     Nothing was moved.",
                    self.new
                ),
            ));
        };
        let mut segments: Vec<String> = Vec::new();
        let non_utf8 = || {
            bad_path(
                &self.new,
                format!(
                    "{} resolves to a non-UTF-8 path. Nothing was moved.",
                    self.new
                ),
            )
        };
        let mut walk = root_canon.clone();
        for comp in rel_parent.components() {
            if let std::path::Component::Normal(seg) = comp {
                let seg_str = seg.to_str().ok_or_else(non_utf8)?;
                let child = walk.join(seg_str);
                let seg_exact = match std::fs::symlink_metadata(&child) {
                    Ok(meta) => {
                        exact_entry_name(&walk, seg_str, &meta).map_err(|e| io_to_wire(&e))?
                    }
                    Err(_) => seg_str.to_owned(),
                };
                walk = walk.join(&seg_exact);
                segments.push(seg_exact);
            }
        }
        for seg in missing_tail.iter().rev() {
            segments.push(seg.to_str().ok_or_else(non_utf8)?.to_owned());
        }
        if let Some(leaf) = self.new_abs.file_name() {
            segments.push(leaf.to_str().ok_or_else(non_utf8)?.to_owned());
        }
        let canon_new = segments.join("/");
        if let Err(mut err) = check_machinery_floor("NEW", &canon_new) {
            if canon_new != self.new {
                err.path = Some(Path(self.new.clone()));
                if let Some(msg) = err.message.as_mut() {
                    *msg = format!("NEW {} (resolves to {canon_new}): {msg}", self.new);
                }
            }
            return Err(err);
        }
        for prefix in &self.immutable {
            if planner::under_prefix(prefix, &canon_new) {
                return Err(bad_path(
                    &self.new,
                    format!(
                        "NEW {} (resolves to {canon_new}) lies under the immutable prefix \
                         {prefix} — a move into, out of, or across a frozen tree is a write to \
                         it. Nothing was moved.",
                        self.new
                    ),
                ));
            }
        }
        Ok(())
    }

    /// NEW was free when the landing began and is not at the rename: a writer
    /// outside the lock put something there, and it stays. `unrestored` is
    /// how many rewritten files could not be rolled back without overwriting a
    /// newer save.
    fn taken_while_landing(&self, unrestored: usize) -> Box<ErrorBody> {
        bad_path(
            &self.new,
            if unrestored == 0 {
                if self.new_abs.is_dir() {
                    format!(
                        "{new} is occupied by a directory — it was taken while the move was \
                         landing. Nothing was moved. Remove or move {new} away before retrying, \
                         or running the same move again will take the into-form and place {old} \
                         inside {new}.",
                        new = self.new,
                        old = self.old
                    )
                } else {
                    format!(
                        "{} is occupied — it was taken while the move was landing. Nothing was \
                         moved.",
                        self.new
                    )
                }
            } else {
                format!(
                    "{new} is occupied — it was taken while the move was landing. {old} is not \
                     renamed, and {unrestored} file(s) that named it already name {new}. Move \
                     what is at {new} away with a plain filesystem `mv` (not `mrd move`, which \
                     would retarget those links; remove any directory at {new} before retrying so \
                     the retry does not take the into-form) and run the same move again to finish \
                     it.",
                    new = self.new,
                    old = self.old
                )
            },
        )
    }

    /// A failure after the rename: the move stands, and the caller must not run
    /// it again.
    fn moved_but(&self, e: &ErrorBody) -> Box<ErrorBody> {
        let why = e.cause.as_deref().or(e.message.as_deref());
        io_refusal(format!(
            "{} was moved to {} and every reference is rewritten; only the check after the move \
             failed ({}). Do not run the move again",
            self.old,
            self.new,
            why.unwrap_or("no reason given")
        ))
    }

    /// The path the corpus walk finds the moved file or directory at: NEW with
    /// every symlinked directory above it resolved. The walk follows none, so
    /// behind one this is not NEW, and a link that names NEW dangles. `None`
    /// when the walk has no name for it.
    fn landed_at(&self, root: &fs::WorkspaceRoot) -> std::io::Result<Option<String>> {
        let (Some(parent), Some(name)) = (self.new_abs.parent(), self.new_abs.file_name()) else {
            return Ok(None);
        };
        let real = parent.canonicalize()?.join(name);
        Ok(real
            .strip_prefix(root.0.canonicalize()?)
            .ok()
            .and_then(|rel| rel.to_str())
            .map(str::to_owned))
    }

    /// The outcome that wrote nothing: a dry run, or a refused plan.
    fn unapplied(self, plan: MovePlan, dry: bool) -> Result<RelocateOutcome, Box<ErrorBody>> {
        let on_disk = self.count(&self.old_abs)?;
        Ok(RelocateOutcome {
            moved_outside_domain: on_disk.saturating_sub(plan.renames.len()),
            old: self.old,
            new: self.new,
            is_dir: self.is_dir,
            plan,
            read_back: None,
            applied: false,
            dry,
        })
    }

    /// How many files the move carries, counted where they are now.
    fn count(&self, at: &FsPath) -> Result<usize, Box<ErrorBody>> {
        if self.is_dir {
            count_files(at).map_err(|e| io_to_wire(&e))
        } else {
            Ok(1)
        }
    }
}

/// The corpus as this process holds it, brought current by one stat sweep and
/// the bytes of what moved ([`fs::DomainCache`], [`fs::update_corpus`]).
struct World {
    cache: fs::DomainCache,
    at: fs::CorpusUpdate,
}

impl World {
    fn new() -> Self {
        World {
            cache: fs::DomainCache::new(),
            at: fs::CorpusUpdate {
                index: Arc::default(),
                docs: model::Docs::new(),
                unserved: BTreeMap::new(),
                leaves: model::Leaves::new(),
                root: model::MerkleRoot(String::new()),
                parsed: 0,
                indexed: 0,
                touched: Vec::new(),
            },
        }
    }

    /// The members that moved since this corpus was current, and the fold they
    /// lead to. One stat sweep; a member another writer takes away under it is
    /// one that moved.
    fn moves(
        &mut self,
        root: &fs::WorkspaceRoot,
    ) -> Result<(model::MerkleRoot, Vec<fs::LeafMove>), Box<ErrorBody>> {
        let fold = self
            .cache
            .moving_root(root)
            .map_err(|e| io_refusal(e.to_string()))?;
        let moves = self
            .cache
            .leaf_delta_plan(Some(&self.at.root), &self.at.leaves)
            .into_moves(&self.at.leaves);
        Ok((fold, moves))
    }

    /// Bounded [`Self::moves`] for the fallback path under `write.lock`:
    /// returns `Ok(None)` before reading or hashing any mover's bytes if more
    /// than `max_movers` members changed or vanished.
    fn moves_bounded(
        &mut self,
        root: &fs::WorkspaceRoot,
        max_movers: usize,
    ) -> Result<Option<(model::MerkleRoot, Vec<fs::LeafMove>)>, Box<ErrorBody>> {
        let Some(fold) = self
            .cache
            .moving_root_bounded(root, max_movers)
            .map_err(|e| io_refusal(e.to_string()))?
        else {
            return Ok(None);
        };
        let moves = self
            .cache
            .leaf_delta_plan(Some(&self.at.root), &self.at.leaves)
            .into_moves(&self.at.leaves);
        Ok(Some((fold, moves)))
    }

    /// True when the hash-domain scope on disk still matches the scope this
    /// world's cache observed.
    fn scope_unchanged(&self, root: &fs::WorkspaceRoot) -> bool {
        let Ok(live_scope) = fs::domain::Scope::load(root) else {
            return false;
        };
        self.cache.overlay_scope().ok() == Some(&live_scope)
    }

    /// Apply a small vouched dirty set (`<= MAX_DRIFT_FILES`) directly into
    /// `self.cache` without stat'ing the rest of the tree. Returns `None`
    /// when the domain scope moved or a dirty path needs a full sweep fallback.
    fn apply_dirty_md(
        &mut self,
        root: &fs::WorkspaceRoot,
        dirty: &[PathBuf],
    ) -> Option<(model::MerkleRoot, Vec<fs::LeafMove>)> {
        let live_scope = fs::domain::Scope::load(root).ok()?;
        let seen_scope = self.cache.overlay_scope().ok()?;
        if *seen_scope != live_scope {
            return None;
        }
        let domain = live_scope.domain;
        for rel in dirty {
            if !domain.contains(rel) {
                continue;
            }
            let abs = root.0.join(rel);
            match std::fs::symlink_metadata(&abs) {
                Ok(meta) if meta.file_type().is_file() => {
                    match fs::read_member_nofollow(&root.0, rel) {
                        Ok(Some(bytes)) => {
                            let digest = model::leaf_digest(&bytes);
                            self.cache.absorb_leaf(rel, digest).ok()?;
                        }
                        Ok(None) => {
                            self.cache.absorb_remove(rel).ok()?;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            self.cache.absorb_remove(rel).ok()?;
                        }
                        Err(_) => return None,
                    }
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    self.cache.absorb_remove(rel).ok()?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.cache.absorb_remove(rel).ok()?;
                }
                Ok(_) | Err(_) => return None,
            }
        }
        let fold = self.cache.overlay_root().ok()?;
        let moves = self
            .cache
            .leaf_delta_plan(Some(&self.at.root), &self.at.leaves)
            .into_moves(&self.at.leaves);
        Some((fold, moves))
    }

    /// The canvas carriers of the tree the last [`Self::moves`] walked, read
    /// now.
    fn canvases(&self, root: &fs::WorkspaceRoot) -> Result<planner::Canvases, Box<ErrorBody>> {
        Ok(fs::canvas::canvas_files_at(root, &self.cache)
            .map_err(|e| io_refusal(e.to_string()))?
            .into_iter()
            .collect())
    }

    /// Read `moves` in; answers the corpus as it was before them.
    fn absorb(
        &mut self,
        root: &fs::WorkspaceRoot,
        fold: &model::MerkleRoot,
        moves: &[fs::LeafMove],
    ) -> Result<fs::CorpusUpdate, Box<ErrorBody>> {
        let prior = fs::CorpusPrior {
            docs: &self.at.docs,
            unserved: &self.at.unserved,
            leaves: &self.at.leaves,
            // The first pass builds the index once, over the finished map.
            index: (!self.at.leaves.is_empty()).then_some(&self.at.index),
        };
        let next = fs::update_corpus(root, &prior, moves, Some(fold))
            .map_err(|e| io_refusal(e.to_string()))?;
        Ok(std::mem::replace(&mut self.at, next))
    }

    /// Catch up until a pass finds few members moved, so the check under the
    /// lock has as little as possible left to read. A corpus that never settles
    /// is planned as it stands; the lock's own bound answers for it.
    fn settle(
        &mut self,
        root: &fs::WorkspaceRoot,
        mut watch: Option<&mut MoveWatch>,
    ) -> Result<(), Box<ErrorBody>> {
        for _ in 0..MAX_MOVE_ATTEMPTS {
            if let Some(w) = watch.as_deref() {
                w.begin_window();
            }
            let phase = timing::phase("move.world");
            let (fold, moves) = self.moves(root)?;
            if !moves.is_empty() {
                self.absorb(root, &fold, &moves)?;
            }
            phase.stop();
            if moves.len() <= MAX_DRIFT_FILES {
                break;
            }
            // Cold pass read many files; if the watcher is already armed on
            // `.meridian/cookies` and proves nothing changed while that pass
            // ran, the corpus is already settled without a second tree sweep.
            if watch
                .as_deref_mut()
                .is_some_and(MoveWatch::is_clean_without_creating_dirs)
            {
                break;
            }
        }
        Ok(())
    }
}

/// One staged replacement with its pre- and post-image bytes so a failed
/// rename can restore the file under the write lock without overwriting a
/// newer outside save.
struct StagedItem {
    path: String,
    staged: fs::StagedReplace,
    pre_image: Vec<u8>,
    post_image: Vec<u8>,
    /// Ambient `(link_key -> post_dest)` pairs this rewrite mints for moved
    /// pages (non-empty means this item enters `new_items` and the move journal).
    minted: BTreeMap<String, String>,
    /// Superseded `link_key(&r.old)` keys replaced by this rewrite.
    retired: BTreeSet<String>,
}

/// Every rewrite of a plan, composed, guarded and staged beside its
/// destination. Nothing at a destination has changed; dropping it removes the
/// staged files.
struct Staged {
    pages: Vec<StagedItem>,
    /// A canvas carries no document to seal: its bytes land raw (`move.md` §4
    /// class 5).
    canvases: Vec<StagedItem>,
}

/// Failure while staging a rewrite off `write.lock`.
enum StageError {
    /// The referring file or its parent directory vanished or moved away
    /// between `settle` and `Staged::of`: the caller replans.
    Vanished(String),
    /// A real refusal (stored-form guard, permission denied, ENOSPC, …).
    Wire(Box<ErrorBody>),
}

fn staging_io_error(path: &str, err: &std::io::Error) -> StageError {
    if err.kind() == std::io::ErrorKind::NotFound {
        return StageError::Vanished(path.to_owned());
    }
    let mut wire = io_to_wire(err);
    wire.path = Some(Path(path.to_owned()));
    let base = wire.message.unwrap_or_else(|| err.to_string());
    wire.message = Some(format!("{base}. Nothing was moved."));
    StageError::Wire(wire)
}

fn ensure_staging_dir(
    root: &fs::WorkspaceRoot,
    staging_dir: &FsPath,
) -> Result<(), Box<ErrorBody>> {
    ensure_real_dir(&root.0.join(".meridian"), "move staging")?;
    ensure_real_dir(staging_dir, "move staging")?;
    Ok(())
}

impl Staged {
    fn of(
        root: &fs::WorkspaceRoot,
        staging_dir: &FsPath,
        plan: &MovePlan,
        docs: &model::Docs,
        canvases: &planner::Canvases,
    ) -> Result<Self, StageError> {
        if !plan.rewrites.is_empty() || !plan.canvases.is_empty() {
            ensure_staging_dir(root, staging_dir).map_err(StageError::Wire)?;
        }
        let mut pages = Vec::with_capacity(plan.rewrites.len());
        for file in &plan.rewrites {
            pages.push(stage_page(root, staging_dir, file, docs)?);
        }
        let mut raw = Vec::with_capacity(plan.canvases.len());
        for file in &plan.canvases {
            let planned = canvases
                .get(&file.path)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .ok_or_else(|| {
                    StageError::Wire(io_refusal(format!(
                        "{} stopped reading as a canvas while the plan was being composed. \
                         Nothing was moved.",
                        file.path
                    )))
                })?;
            let rewritten = file.apply(planned);
            let staged = fs::stage_replace_bytes_in(
                root,
                staging_dir,
                FsPath::new(&file.path),
                planned.as_bytes(),
                rewritten.as_bytes(),
            )
            .map_err(|e| staging_io_error(&file.path, &e))?;
            let (minted, retired) = file_minted_links(file);
            raw.push(StagedItem {
                path: file.path.clone(),
                staged,
                pre_image: planned.as_bytes().to_vec(),
                post_image: rewritten.into_bytes(),
                minted,
                retired,
            });
        }
        Ok(Staged {
            pages,
            canvases: raw,
        })
    }
}

/// One page's rewrite, passed through the stored-form guard and staged against
/// the bytes its spans index.
fn stage_page(
    root: &fs::WorkspaceRoot,
    staging_dir: &FsPath,
    file: &FileRewrite,
    docs: &model::Docs,
) -> Result<StagedItem, StageError> {
    let Some(doc) = docs.get(&file.path) else {
        return Err(StageError::Vanished(file.path.clone()));
    };
    let candidate = model::candidate_of_body(&file.path, file.apply(&doc.raw));
    stored_form_guard_lazy(Some(doc), &candidate, &Path(file.path.clone()))
        .map_err(StageError::Wire)?;
    let staged = fs::stage_replace_in(
        root,
        staging_dir,
        FsPath::new(&file.path),
        doc.raw.as_bytes(),
        &candidate,
    )
    .map_err(|e| staging_io_error(&file.path, &e))?;
    let (minted, retired) = file_minted_links(file);
    Ok(StagedItem {
        path: file.path.clone(),
        staged,
        pre_image: doc.raw.as_bytes().to_vec(),
        post_image: candidate.raw().as_bytes().to_vec(),
        minted,
        retired,
    })
}

enum RefreshOutcome {
    Current,
    Updated,
    Replan(String),
}

/// Absorb `moves` into `world`, refresh the prepared plan, and re-stage only
/// the pages whose rewrites changed.
#[allow(clippy::too_many_arguments)]
fn refresh_staged(
    root: &fs::WorkspaceRoot,
    staging_dir: &FsPath,
    spec: &MoveSpec,
    world: &mut World,
    prepared: &mut planner::Prepared,
    staged: &mut Staged,
    fold: &model::MerkleRoot,
    moves: &[fs::LeafMove],
) -> Result<RefreshOutcome, Box<ErrorBody>> {
    if moves.len() > MAX_DRIFT_FILES {
        return Ok(RefreshOutcome::Replan(format!(
            "{} members changed (limit {MAX_DRIFT_FILES})",
            moves.len()
        )));
    }
    if moves.is_empty() {
        return Ok(RefreshOutcome::Current);
    }
    let was = world.absorb(root, fold, moves)?;
    let now = &world.at;
    let Some(pages) = prepared.refresh(spec, &was.docs, &now.index, &now.docs, &now.touched) else {
        let example = now
            .touched
            .first()
            .map_or_else(String::new, |p| format!(", e.g. {p}"));
        return Ok(RefreshOutcome::Replan(format!(
            "concurrent change affected OLD or plan resolution keys{example}"
        )));
    };
    if pages.iter().any(|(_, r)| r.is_some()) {
        ensure_staging_dir(root, staging_dir)?;
    }
    for (path, rewrite) in pages {
        staged.pages.retain(|item| item.path != path);
        if let Some(file) = rewrite {
            match stage_page(root, staging_dir, &file, &now.docs) {
                Ok(item) => staged.pages.push(item),
                Err(StageError::Vanished(p)) => {
                    return Ok(RefreshOutcome::Replan(format!(
                        "referrer {p} moved or vanished during re-staging"
                    )));
                }
                Err(StageError::Wire(e)) => return Err(e),
            }
        }
    }
    staged.pages.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(RefreshOutcome::Updated)
}

enum LandOutcome {
    Landed(Landed),
    Replan(String),
}

/// What the lock's hold leaves for the receipt.
struct Landed {
    /// No member moved after the plan was made.
    current: bool,
    read: ReadBack,
    /// Files the rename carried, corpus members or not.
    on_disk: usize,
}

/// The landing, under the write lock: bring the plan current, land every
/// referring page, fsync each distinct parent directory once, rename OLD last
/// (`move.md` §9), and read back what was touched (rewritten canvases included).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn land(
    root: &fs::WorkspaceRoot,
    staging_dir: &FsPath,
    ops: &Operands,
    spec: &MoveSpec,
    raw_journal: &MoveJournal,
    world: &mut World,
    watch: Option<&mut MoveWatch>,
    is_last_attempt: bool,
    (prepared, canvases): (&mut planner::Prepared, &planner::Canvases),
    mut staged: Staged,
    case_only: bool,
    at: &mut dyn FnMut(Step),
) -> Result<LandOutcome, Box<ErrorBody>> {
    let verify = timing::phase("move.verify");
    // Verify the recovery journal under write.lock still matches what the plan
    // was built with (including observed live digests of any outside-edited
    // entries); if anything changed meanwhile, replan.
    if read_move_journal(root, &ops.old, &ops.new, &ops.old_abs)? != *raw_journal {
        return Ok(LandOutcome::Replan(
            "move recovery journal changed before write.lock".to_owned(),
        ));
    }
    let signal = match watch {
        Some(w) => w.verify_under_lock(),
        None => VerifySignal::Fallback,
    };
    let verify_sweep = |world: &mut World,
                        prepared: &mut planner::Prepared,
                        staged: &mut Staged|
     -> Result<RefreshOutcome, Box<ErrorBody>> {
        let (fold, moves) = if is_last_attempt {
            world.moves(root)?
        } else {
            let Some(found) = world.moves_bounded(root, MAX_DRIFT_FILES)? else {
                return Ok(RefreshOutcome::Replan(format!(
                    "more than {MAX_DRIFT_FILES} members changed under write.lock"
                )));
            };
            found
        };
        refresh_staged(
            root,
            staging_dir,
            spec,
            world,
            prepared,
            staged,
            &fold,
            &moves,
        )
    };
    let (current, canvases_verified) = match signal {
        VerifySignal::Clean if world.scope_unchanged(root) => (true, true),
        VerifySignal::Replan if !is_last_attempt => {
            return Ok(LandOutcome::Replan(format!(
                "more than {MAX_DRIFT_FILES} pages or a .canvas changed during planning"
            )));
        }
        VerifySignal::DirtyMd(dirty) => {
            if let Some((fold, moves)) = world.apply_dirty_md(root, &dirty) {
                match refresh_staged(
                    root,
                    staging_dir,
                    spec,
                    world,
                    prepared,
                    &mut staged,
                    &fold,
                    &moves,
                )? {
                    RefreshOutcome::Current => (true, true),
                    RefreshOutcome::Updated => (false, true),
                    RefreshOutcome::Replan(r) => return Ok(LandOutcome::Replan(r)),
                }
            } else {
                match verify_sweep(world, prepared, &mut staged)? {
                    RefreshOutcome::Current => (true, false),
                    RefreshOutcome::Updated => (false, false),
                    RefreshOutcome::Replan(r) => return Ok(LandOutcome::Replan(r)),
                }
            }
        }
        VerifySignal::Clean | VerifySignal::Replan | VerifySignal::Fallback => {
            match verify_sweep(world, prepared, &mut staged)? {
                RefreshOutcome::Current => (true, false),
                RefreshOutcome::Updated => (false, false),
                RefreshOutcome::Replan(r) => return Ok(LandOutcome::Replan(r)),
            }
        }
    };
    // When verification used the stat sweep, compare canvases too: a canvas is
    // no corpus member, so the sweep did not read its bytes.
    if !canvases_verified && world.canvases(root)? != *canvases {
        return Ok(LandOutcome::Replan(
            "a .canvas file changed during planning".to_owned(),
        ));
    }
    verify.stop();
    // NEW's directory is made before the first page names NEW: a move that
    // cannot have one has rewritten nothing, and any directory this call made
    // is removed on drop if the move exits without renaming.
    // Verify canonical destination confinement BEFORE creating any missing
    // parent directories so a TOCTOU symlink swap during verify cannot cause
    // mkdir outside the root, into machinery, or into an --immutable prefix.
    let old_meta = metadata_of(&ops.old, &ops.old_abs)?;
    ops.check_rename_target(root, &old_meta)?;
    // Prune stale move journals under write.lock BEFORE create_dir_all_tracked
    // creates any missing parent directory of NEW (so an unrelated move cannot
    // recreate an externally deleted OLD dir and inherit its stale journal).
    // `metadata_of(&ops.old, &ops.old_abs)` just proved this move's own OLD
    // exists, so this move's own journal is never pruned here.
    prune_stale_move_journals(root);
    let mut created_dirs = match ops.new_abs.parent() {
        Some(parent) => create_dir_all_tracked(parent).map_err(|e| io_to_wire(&e))?,
        None => CreatedDirs::default(),
    };
    ops.check_rename_target(root, &old_meta)?;
    check_renames_in_domain(root, ops, &prepared.plan.renames)?;
    let total = staged.pages.len() + staged.canvases.len();
    if total > 0 {
        probe_rename_possible(&ops.old_abs, &ops.new_abs).map_err(|e| io_to_wire(&e))?;
    }
    at(Step::Landing);

    let commit = timing::phase("move.commit");
    let rewritten: Vec<String> = staged.pages.iter().map(|item| item.path.clone()).collect();
    let mut rewritten_canvases: Vec<String> = staged
        .canvases
        .iter()
        .map(|item| item.path.clone())
        .collect();
    rewritten_canvases.sort();
    // Commit disambiguation-only rewrites ahead of rewrites that mint NEW, and
    // persist the durable recovery journal before committing ANY file when at
    // least one file mints NEW so an unwritable journal aborts with nothing
    // written (`move.md` §9).
    let (new_items, disambig_items): (Vec<StagedItem>, Vec<StagedItem>) = staged
        .pages
        .into_iter()
        .chain(staged.canvases)
        .partition(|item| !item.minted.is_empty());
    // Carry forward ONLY entries admitted into `spec.resuming_minted` so
    // uncommitted outside-edited files never keep a zero-commit journal alive
    // across rollbacks and always record their fresh `pre` digest when they
    // enter `new_items`.
    let prior_entries: BTreeMap<String, JournalEntry> = raw_journal
        .entries
        .iter()
        .filter(|(path, _)| spec.resuming_minted.contains_key(path.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let has_journal_updates = !new_items.is_empty()
        || disambig_items
            .iter()
            .any(|item| prior_entries.contains_key(&item.path));
    if has_journal_updates {
        let mut planned_entries = prior_entries.clone();
        for item in disambig_items
            .iter()
            .filter(|item| prior_entries.contains_key(&item.path))
            .chain(new_items.iter())
        {
            let incoming = JournalEntry {
                pre: leaf_digest_hex(&item.pre_image),
                post: leaf_digest_hex(&item.post_image),
                minted: item.minted.clone(),
                legacy_full_path: false,
                retired: item.retired.clone(),
                pending: None,
            };
            // Attach uncommitted upgrades to `existing.pending` without
            // mutating committed `(post, minted)` so `read_move_journal`
            // collapses `pending` on `live == pending.post`, discards it when
            // `live` matches `post` or `pending.pre` (or leaves `minted`
            // unchanged), and fails closed otherwise (`move.md` §9).
            planned_entries
                .entry(item.path.clone())
                .and_modify(|existing| stage_pending_journal_entry(existing, &incoming))
                .or_insert(incoming);
        }
        if let Err(err) = write_move_journal(root, &ops.old, &ops.new, &planned_entries, None) {
            sync_journal_after_failure(root, ops, &prior_entries, &BTreeMap::new(), None);
            return Err(err);
        }
        at(Step::JournalWritten);
    }
    let mut committed: Vec<CommittedItem> = Vec::with_capacity(total);
    let mut dirs_to_sync: BTreeSet<PathBuf> = BTreeSet::new();
    for item in disambig_items.into_iter().chain(new_items) {
        let track_in_journal = !item.minted.is_empty() || prior_entries.contains_key(&item.path);
        match item.staged.commit_unsynced() {
            Ok(parent) => {
                if !parent.as_os_str().is_empty() {
                    dirs_to_sync.insert(parent);
                }
                committed.push(CommittedItem {
                    path: item.path,
                    pre_image: item.pre_image,
                    post_image: item.post_image,
                    minted: item.minted,
                    retired: item.retired,
                    track_in_journal,
                });
            }
            Err(e) => {
                if !fs::is_write_conflict(&e) {
                    let (kept, surviving_new) = rollback_committed_tracked(root, &committed);
                    sync_journal_after_failure(root, ops, &prior_entries, &surviving_new, None);
                    if kept == 0 {
                        return Err(io_to_wire(&e));
                    }
                    return Err(io_refusal(format!(
                        "failed writing {} ({e}): {kept} of {total} file(s) already name {} and \
                         {} is not renamed",
                        item.path, ops.new, ops.old
                    )));
                }
                let landed = committed.len();
                if landed == 0 {
                    sync_journal_after_failure(root, ops, &prior_entries, &BTreeMap::new(), None);
                    return Ok(LandOutcome::Replan(format!(
                        "{} changed outside .meridian/write.lock before landing",
                        item.path
                    )));
                }
                let committed_new: BTreeMap<String, JournalEntry> = committed
                    .iter()
                    .filter(|c| c.track_in_journal)
                    .map(|c| {
                        (
                            c.path.clone(),
                            JournalEntry {
                                pre: leaf_digest_hex(&c.pre_image),
                                post: leaf_digest_hex(&c.post_image),
                                minted: c.minted.clone(),
                                legacy_full_path: false,
                                retired: c.retired.clone(),
                                pending: None,
                            },
                        )
                    })
                    .collect();
                sync_journal_after_failure(root, ops, &prior_entries, &committed_new, None);
                return Err(io_refusal(format!(
                    "{} was changed by a writer outside .meridian/write.lock while the move was \
                     landing: {landed} of {total} files are rewritten and {} is not renamed. Run \
                     the same move again to finish it",
                    item.path, ops.old
                )));
            }
        }
    }
    // Fsync each distinct parent directory once before renaming OLD so every
    // rewritten referrer is durable in §9 crash order without O(referrers)
    // redundant directory fsyncs.
    for dir in dirs_to_sync {
        if let Err(e) = fs::honest_sync_path(&dir) {
            timing::say!(
                "move: dir sync failed after commit on {}: {e}",
                dir.display()
            );
        }
    }

    // The rename is the last act (`move.md` §9).
    at(Step::Renaming);
    let rename_res: Result<(), CaseRenameErr> = if case_only {
        rename_case_only(&ops.old_abs, &ops.new_abs)
    } else {
        fs::rename_new(&ops.old_abs, &ops.new_abs).map_err(CaseRenameErr::Io)
    };
    if let Err(err) = rename_res {
        let (kept, surviving_new) = rollback_committed_tracked(root, &committed);
        match err {
            CaseRenameErr::Stranded {
                tmp,
                step2,
                restore,
            } => {
                let rel_tmp = tmp
                    .strip_prefix(&root.0)
                    .map_or_else(|_| tmp.display().to_string(), |p| p.display().to_string());
                sync_journal_after_failure(
                    root,
                    ops,
                    &prior_entries,
                    &surviving_new,
                    Some(&rel_tmp),
                );
                let suffix = if kept == 0 {
                    "every rewritten file was restored".to_owned()
                } else {
                    format!("{kept} of {total} file(s) still name {}", ops.new)
                };
                return Err(io_refusal(format!(
                    "case-only rename {} -> {} failed ({step2}) after moving {} to temporary \
                     path `{rel_tmp}`, and restoring {} also failed ({restore}): {}'s bytes \
                     remain at `{rel_tmp}` (move it back with a plain filesystem `mv`); {suffix}",
                    ops.old, ops.new, ops.old, ops.old, ops.old
                )));
            }
            CaseRenameErr::Io(e) => {
                sync_journal_after_failure(root, ops, &prior_entries, &surviving_new, None);
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(ops.taken_while_landing(kept));
                }
                if kept == 0 {
                    return Err(io_to_wire(&e));
                }
                return Err(io_refusal(format!(
                    "rename {} -> {} failed ({e}): {kept} of {total} file(s) already name {} and \
                     {} is not renamed",
                    ops.old, ops.new, ops.new, ops.old
                )));
            }
        }
    }
    created_dirs.keep();
    at(Step::Renamed);
    for dir in [ops.old_abs.parent(), ops.new_abs.parent()]
        .into_iter()
        .flatten()
    {
        fs::honest_sync_path(dir).map_err(|e| ops.moved_but(&io_to_wire(&e)))?;
    }
    // Clear and prune only after the rename's parent directories are synced so
    // power loss cannot persist journal deletion while losing the rename.
    clear_move_journal(root, &ops.old, &ops.new);
    prune_stale_move_journals(root);
    let landed = Landed {
        current,
        read: ReadBack::take(
            root,
            ops,
            &world.at.docs,
            &rewritten,
            canvases,
            &rewritten_canvases,
        )
        .map_err(|e| ops.moved_but(&e))?,
        on_disk: ops.count(&ops.new_abs).map_err(|e| ops.moved_but(&e))?,
    };
    commit.stop();
    Ok(LandOutcome::Landed(landed))
}

/// What the disk held, under the lock, at every path the move touched.
struct ReadBack {
    /// `(path now, path before, bytes)`: every corpus member under NEW and
    /// every rewritten page. `bytes` is `None` for a page the rename carried
    /// unchanged, whose document is the corpus's own.
    pages: Vec<(String, String, Option<Vec<u8>>)>,
    /// The workspace's `.canvas` carriers at the generation the lock saw:
    /// rewritten canvases re-read from disk under the lock, untouched canvases
    /// carried from the locked snapshot (with moved canvases re-keyed to NEW).
    canvases: planner::Canvases,
}

impl ReadBack {
    fn take(
        root: &fs::WorkspaceRoot,
        ops: &Operands,
        docs: &model::Docs,
        rewritten: &[String],
        locked_canvases: &planner::Canvases,
        rewritten_canvases: &[String],
    ) -> Result<Self, Box<ErrorBody>> {
        let read = |path: &str| {
            fs::read_member_nofollow(&root.0, FsPath::new(path)).map_err(|e| io_to_wire(&e))
        };
        let domain = fs::domain::Domain::load(root).map_err(|e| io_refusal(e.to_string()))?;
        let landed_new = ops.landed_at(root).map_err(|e| io_to_wire(&e))?;
        let members = match &landed_new {
            Some(new) => fs::hash_domain_under(root, &domain, FsPath::new(new))
                .map_err(|e| io_refusal(e.to_string()))?,
            None => Vec::new(),
        };
        let new = landed_new.as_deref().unwrap_or(&ops.new);
        let mut pages = Vec::with_capacity(members.len() + rewritten.len());
        for member in members {
            let Some(now) = member.to_str() else { continue };
            let before = format!("{}{}", ops.old, &now[new.len()..]);
            let carried = docs.contains_key(&before) && rewritten.binary_search(&before).is_err();
            let bytes = if carried {
                None
            } else {
                let Some(bytes) = read(now)? else { continue };
                Some(bytes)
            };
            pages.push((now.to_owned(), before, bytes));
        }
        for path in rewritten {
            if planner::under_prefix(&ops.old, path) {
                continue;
            }
            if let Some(bytes) = read(path)? {
                pages.push((path.clone(), path.clone(), Some(bytes)));
            }
        }
        let old_prefix = format!("{}/", ops.old);
        let mut canvases = planner::Canvases::new();
        for (path, bytes) in locked_canvases {
            let moved_rel = if ops.is_dir {
                path.strip_prefix(&old_prefix)
            } else if path == &ops.old {
                Some("")
            } else {
                None
            };
            let now_path = match moved_rel {
                Some(rest) => {
                    let Some(landed) = landed_new.as_deref() else {
                        continue;
                    };
                    let candidate = if rest.is_empty() {
                        landed.to_owned()
                    } else {
                        format!("{landed}/{rest}")
                    };
                    let cand_path = FsPath::new(&candidate);
                    if cand_path.extension().is_none_or(|e| e != "canvas")
                        || domain.path_exclusion(cand_path).is_some()
                    {
                        continue;
                    }
                    candidate
                }
                None => path.clone(),
            };
            if rewritten_canvases.binary_search(path).is_ok() {
                if let Some(fresh) = read(&now_path)? {
                    canvases.insert(now_path, fresh);
                }
            } else {
                canvases.insert(now_path, bytes.clone());
            }
        }
        // Discover any `.canvas` carriers that entered the carrier domain via
        // this move (e.g. moved out of an excluded directory or renamed to
        // `.canvas`), scanning only under `landed_new`.
        if let Some(landed) = landed_new.as_deref() {
            let entered = fs::canvas_domain_under(root, &domain, FsPath::new(landed))
                .map_err(|e| io_refusal(e.to_string()))?;
            for rel in entered {
                let Some(now) = rel.to_str() else { continue };
                if !canvases.contains_key(now)
                    && let Some(fresh) = read(now)?
                {
                    canvases.insert(now.to_owned(), fresh);
                }
            }
        }
        Ok(ReadBack { pages, canvases })
    }

    /// The census of the corpus `at`, the one the lock saw, with every page
    /// `plan` moved or rewrote (and every member at or under `ops.old`)
    /// replaced by what was read back.
    fn census(self, at: &fs::CorpusUpdate, ops: &Operands, plan: &MovePlan) -> LinkCensus {
        let mut docs = at.docs.clone();
        let mut index = model::CorpusIndex::clone(&at.index);
        let mut under_old: Vec<&String> = Vec::new();
        if ops.is_dir {
            let prefix = format!("{}/", ops.old);
            for path in at.docs.keys() {
                if path.starts_with(&prefix) {
                    under_old.push(path);
                }
            }
        } else if at.docs.contains_key(&ops.old) {
            under_old.push(&ops.old);
        }
        let touched = plan
            .renames
            .iter()
            .map(|(old, _)| old)
            .chain(under_old)
            .chain(plan.rewrites.iter().map(|f| &f.path));
        for path in touched {
            if let Some(doc) = docs.remove(path) {
                index.remove(path, &doc);
            }
        }
        for (now, before, bytes) in self.pages {
            let doc = match bytes {
                None => at.docs.get(&before).cloned(),
                // Not UTF-8: a member with no links (`fs::build_corpus`).
                Some(bytes) => String::from_utf8(bytes).ok().map(|text| {
                    let nodes = syntax::parse(&text);
                    Arc::new(model::build(text, nodes))
                }),
            };
            if let Some(doc) = doc {
                index.insert_ordered(&now, &doc);
                docs.insert(now, doc);
            }
        }
        planner::link_census(&index, &docs, &self.canvases)
    }
}

/// The `ambiguous_ref` refusal a plan with §5 pairs carries: every pair named,
/// nothing written.
#[must_use]
pub fn ambiguity_refusal(plan: &MovePlan) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::AmbiguousRef);
    let pairs: Vec<String> = plan
        .ambiguous
        .iter()
        .map(|a| {
            format!(
                "{}: [[{}]] would resolve between {}",
                a.source,
                a.linkpath,
                a.candidates.join(" and ")
            )
        })
        .collect();
    e.message = Some(format!(
        "refused: the move would leave {} link(s) resolving between two files of one name — \
         {}. Nothing was moved. Rename the destination, qualify those links, or move the twin \
         first.",
        pairs.len(),
        pairs.join("; ")
    ));
    Box::new(e)
}

/// The workspace's `.canvas` carriers (`move.md` §4 class 5), keyed by path.
/// A carrier the walk found but could not read fails the whole move: the door
/// is about to rewrite references, and it promises nothing it did not read.
/// `kept` spares the listing of a directory that has not moved.
#[cfg(test)]
fn canvas_carriers(
    root: &fs::WorkspaceRoot,
    kept: &fs::Listings,
) -> Result<planner::Canvases, Box<ErrorBody>> {
    let domain = fs::domain::Domain::load(root).map_err(|e| io_refusal(e.to_string()))?;
    Ok(fs::canvas::canvas_files_from(root, &domain, kept)
        .map_err(|e| io_refusal(e.to_string()))?
        .into_iter()
        .collect())
}

fn bad_path(path: &str, message: String) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::BadPath);
    e.path = Some(Path(path.to_owned()));
    e.message = Some(message);
    Box::new(e)
}

/// What is at OLD, itself: a symlink is not followed.
fn metadata_of(old: &str, old_abs: &FsPath) -> Result<std::fs::Metadata, Box<ErrorBody>> {
    match std::fs::symlink_metadata(old_abs) {
        Ok(meta) => Ok(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(file_not_found(old)),
        Err(e) => Err(io_to_wire(&e)),
    }
}

/// Refuse any OLD or NEW that names an engine machinery directory: `.git` or
/// `.meridian` at any depth, or `meridian` at the root, ASCII-case-insensitively.
/// Nested content directories named `meridian` (e.g. `agents/meridian/`) are
/// ordinary content and stay movable.
fn check_machinery_floor(which: &str, path: &str) -> Result<(), Box<ErrorBody>> {
    let Some(segment) = path.split('/').enumerate().find_map(|(idx, seg)| {
        let is_machinery = seg.eq_ignore_ascii_case(".git")
            || seg.eq_ignore_ascii_case(".meridian")
            || (idx == 0 && seg.eq_ignore_ascii_case("meridian"));
        is_machinery.then_some(seg)
    }) else {
        return Ok(());
    };
    Err(bad_path(
        path,
        format!(
            "{which} {path} touches engine machinery directory `{segment}` — moving into, out of, \
             or across .git or .meridian (at any depth) or root meridian/ is refused. Nothing was \
             moved."
        ),
    ))
}

/// True when `new_abs` is a case-only rename of `old_abs` inside the same
/// parent directory on a case-insensitive filesystem (not a hard link to a
/// distinct entry on a case-sensitive disk).
fn is_case_only_rename(
    old_abs: &FsPath,
    new_abs: &FsPath,
    old_meta: &std::fs::Metadata,
    new_meta: &std::fs::Metadata,
) -> bool {
    let (Some(old_parent), Some(new_parent)) = (old_abs.parent(), new_abs.parent()) else {
        return false;
    };
    if old_parent != new_parent {
        return false;
    }
    let (Some(old_name), Some(new_name)) = (old_abs.file_name(), new_abs.file_name()) else {
        return false;
    };
    if old_name == new_name || !same_inode(old_meta, new_meta) {
        return false;
    }
    // Require case-folding equality of the leaf names so a sibling hard link
    // with another name (`a/Bar.md` linked to `a/Foo.md`) is never mistaken
    // for a case-only rename of `a/Foo.md`.
    let (Some(old_str), Some(new_str)) = (old_name.to_str(), new_name.to_str()) else {
        return false;
    };
    let fold_matches = old_str.eq_ignore_ascii_case(new_str)
        || (!old_str.is_ascii() && old_str.to_lowercase() == new_str.to_lowercase());
    if !fold_matches {
        return false;
    }
    // On a case-sensitive disk, a hard link at `new_name` appears verbatim in
    // `read_dir(parent)`. On a case-insensitive disk, only `old_name` appears.
    let Ok(entries) = std::fs::read_dir(old_parent) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_name() == new_name {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn check_same_device(
    old: &str,
    new: &str,
    old_abs: &FsPath,
    old_meta: &std::fs::Metadata,
    canon_dest: &FsPath,
) -> Result<(), Box<ErrorBody>> {
    use std::os::unix::fs::MetadataExt;
    let dest_meta = std::fs::metadata(canon_dest).map_err(|e| io_to_wire(&e))?;
    let old_parent = old_abs.parent().unwrap_or(old_abs);
    let old_parent_meta = std::fs::metadata(old_parent).map_err(|e| io_to_wire(&e))?;
    if dest_meta.dev() != old_parent_meta.dev() || dest_meta.dev() != old_meta.dev() {
        return Err(bad_path(
            new,
            format!(
                "{new} lies on a different filesystem from {old} — a move is one atomic rename on \
                 the same filesystem. Nothing was moved."
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_same_device(
    _old: &str,
    _new: &str,
    _old_abs: &FsPath,
    _old_meta: &std::fs::Metadata,
    _canon_dest: &FsPath,
) -> Result<(), Box<ErrorBody>> {
    Ok(())
}

/// Directories created by `land()` for NEW's parent; removed deepest-first on
/// drop if the move exits without renaming (`remove_dir` spares non-empty ones).
#[derive(Default)]
struct CreatedDirs(Vec<PathBuf>);

impl CreatedDirs {
    fn keep(&mut self) {
        self.0.clear();
    }
}

impl Drop for CreatedDirs {
    fn drop(&mut self) {
        for dir in self.0.drain(..).rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn create_dir_all_tracked(target: &FsPath) -> std::io::Result<CreatedDirs> {
    let mut missing = Vec::new();
    let mut cur = target;
    while !cur.as_os_str().is_empty() {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                let Some(parent) = cur.parent() else { break };
                cur = parent;
            }
            Err(e) => return Err(e),
        }
    }
    let mut created = CreatedDirs::default();
    for dir in missing.into_iter().rev() {
        match std::fs::create_dir(&dir) {
            Ok(()) => created.0.push(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(created)
}

/// Prove before the first page commits that a rename from OLD's parent into
/// NEW's parent is permitted (`EACCES`, `EROFS`, `EXDEV`) using a dot-prefixed
/// throwaway file outside the hash domain.
fn probe_rename_possible(old_abs: &FsPath, new_abs: &FsPath) -> std::io::Result<()> {
    let (Some(old_parent), Some(new_parent)) = (old_abs.parent(), new_abs.parent()) else {
        return Ok(());
    };
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // Distinct src and dst names so aliasing parents (via symlink or letter
    // case) still test rename permission without self-colliding with EEXIST.
    let src = old_parent.join(format!(".mrd-move-probe-src.{pid}.{nanos}.tmp"));
    let dst = new_parent.join(format!(".mrd-move-probe-dst.{pid}.{nanos}.tmp"));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&src)?;
    let res = fs::rename_new(&src, &dst);
    let _ = std::fs::remove_file(&dst);
    let _ = std::fs::remove_file(&src);
    res
}

/// Failure from [`rename_case_only`].
enum CaseRenameErr {
    Io(std::io::Error),
    /// On the two-step Linux `casefold` path, step 2 failed and restoring
    /// `tmp -> old_abs` also failed, leaving OLD's bytes at `tmp`.
    Stranded {
        tmp: PathBuf,
        step2: std::io::Error,
        restore: std::io::Error,
    },
}

/// Exclusive rename for a case-only leaf change on a case-insensitive disk:
/// macOS updates directory casing atomically in one `rename(2)` (OLD and NEW
/// are already proved to be the same entry by `is_case_only_rename`); Linux
/// `casefold` treats plain `rename("Foo", "foo")` as a no-op and rejects
/// `RENAME_NOREPLACE` with `EEXIST`, so it steps through a dot-prefixed
/// sibling and reports the temp path if restore also fails (`move.md` §9).
fn rename_case_only(old_abs: &FsPath, new_abs: &FsPath) -> Result<(), CaseRenameErr> {
    #[cfg(target_os = "macos")]
    {
        std::fs::rename(old_abs, new_abs).map_err(CaseRenameErr::Io)
    }
    #[cfg(not(target_os = "macos"))]
    {
        rename_case_only_two_step(old_abs, new_abs, &mut |_| {})
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn rename_case_only_two_step(
    old_abs: &FsPath,
    new_abs: &FsPath,
    after_step1: &mut dyn FnMut(&FsPath),
) -> Result<(), CaseRenameErr> {
    let Some(parent) = old_abs.parent() else {
        return fs::rename_new(old_abs, new_abs).map_err(CaseRenameErr::Io);
    };
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(".mrd-move-case.{pid}.{nanos}.tmp"));
    fs::rename_new(old_abs, &tmp).map_err(CaseRenameErr::Io)?;
    after_step1(&tmp);
    if let Err(step2) = fs::rename_new(&tmp, new_abs) {
        if let Err(restore) = fs::rename_new(&tmp, old_abs) {
            return Err(CaseRenameErr::Stranded {
                tmp,
                step2,
                restore,
            });
        }
        return Err(CaseRenameErr::Io(step2));
    }
    Ok(())
}

struct CommittedItem {
    path: String,
    pre_image: Vec<u8>,
    post_image: Vec<u8>,
    minted: BTreeMap<String, String>,
    retired: BTreeSet<String>,
    track_in_journal: bool,
}

/// Restore every committed file whose live bytes still match what this move
/// wrote (compare-and-replace under the write lock), never overwriting a newer
/// save by an outside writer. Returns `(remaining, surviving_new)`: how many
/// files do not hold their pre-image afterwards and the subset of tracked
/// paths that could not be restored.
fn rollback_committed_tracked(
    root: &fs::WorkspaceRoot,
    committed: &[CommittedItem],
) -> (usize, BTreeMap<String, JournalEntry>) {
    let mut remaining = 0;
    let mut surviving_new = BTreeMap::new();
    for item in committed.iter().rev() {
        let _ = fs::stage_replace_bytes(
            root,
            FsPath::new(&item.path),
            &item.post_image,
            &item.pre_image,
        )
        .and_then(fs::StagedReplace::commit);
        let restored = fs::read_regular_nonblock(&root.0.join(&item.path))
            .is_ok_and(|live| live == item.pre_image);
        if !restored {
            remaining += 1;
            if item.track_in_journal {
                surviving_new.insert(
                    item.path.clone(),
                    JournalEntry {
                        pre: leaf_digest_hex(&item.pre_image),
                        post: leaf_digest_hex(&item.post_image),
                        minted: item.minted.clone(),
                        legacy_full_path: false,
                        retired: item.retired.clone(),
                        pending: None,
                    },
                );
            }
        }
    }
    (remaining, surviving_new)
}

#[cfg(test)]
fn rollback_committed(root: &fs::WorkspaceRoot, committed: &[(String, Vec<u8>, Vec<u8>)]) -> usize {
    let tracked: Vec<CommittedItem> = committed
        .iter()
        .map(|(p, pre, post)| CommittedItem {
            path: p.clone(),
            pre_image: pre.clone(),
            post_image: post.clone(),
            minted: BTreeMap::new(),
            retired: BTreeSet::new(),
            track_in_journal: false,
        })
        .collect();
    rollback_committed_tracked(root, &tracked).0
}

/// How OLD's spelling compares to the path the corpus walk knows it by: no
/// symlinked ancestor directory and exact on-disk casing on every segment.
/// The leaf itself is never followed so a symlink leaf moves as a symlink.
enum OldSpelling {
    Exact,
    Respelled { real: String, via_symlink: bool },
    OutsideRoot,
}

/// Resolve `rel` to its canonical workspace-relative path by canonicalizing its
/// deepest existing ancestor and re-appending any non-existent trailing segments.
/// Returns `Ok(None)` when the canonical path escapes `root_canon`.
fn canonical_relative_dest(
    root_canon: &FsPath,
    root: &fs::WorkspaceRoot,
    rel: &str,
) -> Result<Option<String>, Box<ErrorBody>> {
    let abs = root.0.join(rel);
    let mut existing = abs.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                tail.push(name);
                match existing.parent() {
                    Some(parent) => existing = parent,
                    None => break,
                }
            }
            Err(e) => return Err(io_to_wire(&e)),
        }
    }
    let mut resolved = match existing.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_to_wire(&e)),
    };
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved
        .strip_prefix(root_canon)
        .ok()
        .and_then(|p| p.to_str())
        .map(str::to_owned))
}

/// Refuse `bad_path` if any corpus member under OLD maps to a NEW destination
/// outside the workspace hash domain (`move.md` §2): moving a corpus member
/// into a dot-prefixed folder, a custom-ignored folder, or a non-`.md` name —
/// whether spelled directly or behind a symlinked ancestor — would rewrite
/// links to a path the engine cannot resolve.
///
/// Resolves `ops.new`'s canonical prefix ONCE outside the loop so checking a
/// large directory move pays O(1) filesystem syscalls (even under `write.lock`)
/// and substitutes the prefix in memory per renamed file.
fn check_renames_in_domain(
    root: &fs::WorkspaceRoot,
    ops: &Operands,
    renames: &[(String, String)],
) -> Result<(), Box<ErrorBody>> {
    if renames.is_empty() {
        return Ok(());
    }
    let domain = fs::domain::Domain::load(root).map_err(|e| io_refusal(e.to_string()))?;
    let root_canon = root.0.canonicalize().map_err(|e| io_to_wire(&e))?;
    let Some(canon_new) = canonical_relative_dest(&root_canon, root, &ops.new)? else {
        let (old_path, new_path) = &renames[0];
        return Err(bad_path(
            new_path,
            format!(
                "moving corpus member {old_path} to {new_path} would place it outside the \
                 workspace root — links to it could no longer resolve. Nothing was moved."
            ),
        ));
    };
    let prefix_differs = canon_new != ops.new;
    for (old_path, new_path) in renames {
        if let Some(reason) = domain.exclusion(FsPath::new(new_path)) {
            return Err(bad_path(
                new_path,
                format!(
                    "moving corpus member {old_path} to {new_path} would place it outside the \
                     hash domain ({reason}) — links to it could no longer resolve. Use a plain \
                     filesystem `mv` to remove it from the corpus. Nothing was moved."
                ),
            ));
        }
        if prefix_differs {
            let canon_rel = new_path
                .strip_prefix(&ops.new)
                .map_or_else(|| new_path.clone(), |rest| format!("{canon_new}{rest}"));
            if let Some(reason) = domain.exclusion(FsPath::new(&canon_rel)) {
                return Err(bad_path(
                    new_path,
                    format!(
                        "moving corpus member {old_path} to {new_path} (resolves to {canon_rel}) \
                         would place it outside the hash domain ({reason}) — links to it could no \
                         longer resolve. Use a plain filesystem `mv` to remove it from the corpus. \
                         Nothing was moved."
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Refuse `bad_path` when any existing ancestor directory of NEW differs in
/// letter case from its on-disk directory entry (`move.md` §2), naming the
/// on-disk spelling so `--immutable` and rewritten links match the corpus.
fn check_new_ancestor_casing(root: &fs::WorkspaceRoot, new: &str) -> Result<(), Box<ErrorBody>> {
    let segments: Vec<&str> = new.split('/').collect();
    if segments.len() <= 1 {
        return Ok(());
    }
    let mut cursor = root.0.clone();
    let mut exact: Vec<String> = Vec::with_capacity(segments.len());
    let mut mismatched = false;

    for (idx, &seg) in segments[..segments.len() - 1].iter().enumerate() {
        let next = cursor.join(seg);
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                exact.extend(segments[idx..].iter().map(|s| (*s).to_owned()));
                break;
            }
            Err(_) => return Ok(()),
        };
        let on_disk = exact_entry_name(&cursor, seg, &meta).map_err(|e| io_to_wire(&e))?;
        if on_disk != seg {
            mismatched = true;
        }
        cursor.push(&on_disk);
        exact.push(on_disk);
        if !meta.file_type().is_dir() {
            exact.extend(segments[idx + 1..].iter().map(|s| (*s).to_owned()));
            break;
        }
    }
    if exact.len() < segments.len() {
        exact.push(segments[segments.len() - 1].to_owned());
    }
    if mismatched {
        let real = exact.join("/");
        return Err(bad_path(
            new,
            format!(
                "{new} has an existing ancestor whose letter case differs from disk — spell NEW \
                 as `{real}` so links and --immutable match the corpus. Nothing was moved."
            ),
        ));
    }
    Ok(())
}

/// Refuse `bad_path` when OLD crosses a symlinked directory or differs in
/// letter case from its on-disk directory entries, naming the real path when
/// it lies inside the root (`move.md` §2).
fn check_old_spelling(root: &fs::WorkspaceRoot, old: &str) -> Result<(), Box<ErrorBody>> {
    match inspect_old_spelling(root, old)? {
        OldSpelling::Exact => Ok(()),
        OldSpelling::OutsideRoot => Err(bad_path(
            old,
            format!(
                "{old} resolves outside this workspace through a symlinked directory — a move \
                 stays inside one root. Nothing was moved."
            ),
        )),
        OldSpelling::Respelled {
            real,
            via_symlink: true,
        } => Err(bad_path(
            old,
            format!(
                "{old} is reached through a symlinked directory — the corpus walk follows no \
                 symlinks and knows it as `{real}`. Respell OLD as `{real}`. Nothing was moved."
            ),
        )),
        OldSpelling::Respelled {
            real,
            via_symlink: false,
        } => Err(bad_path(
            old,
            format!(
                "{old} does not match the on-disk spelling `{real}` — the corpus knows it as \
                 `{real}`. Respell OLD as `{real}`. Nothing was moved."
            ),
        )),
    }
}

fn inspect_old_spelling(
    root: &fs::WorkspaceRoot,
    old: &str,
) -> Result<OldSpelling, Box<ErrorBody>> {
    let segments: Vec<&str> = old.split('/').collect();
    let mut cursor = root.0.clone();
    let mut exact = Vec::with_capacity(segments.len());

    for (idx, &seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        let next = cursor.join(seg);
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
            Err(e) => return Err(io_to_wire(&e)),
        };
        if !is_last {
            if meta.file_type().is_symlink() {
                return resolve_symlinked_old(root, old, segments[segments.len() - 1]);
            }
            if !meta.file_type().is_dir() {
                return Err(file_not_found(old));
            }
        }
        let on_disk = exact_entry_name(&cursor, seg, &meta).map_err(|e| io_to_wire(&e))?;
        cursor.push(&on_disk);
        exact.push(on_disk);
    }

    let real = exact.join("/");
    if real == old {
        Ok(OldSpelling::Exact)
    } else {
        Ok(OldSpelling::Respelled {
            real,
            via_symlink: false,
        })
    }
}

/// Resolve OLD when an ancestor directory is a symlink: canonicalize the
/// parent to find the real directory, verify it stays inside `root`, and read
/// each segment's on-disk spelling without following the leaf itself.
fn resolve_symlinked_old(
    root: &fs::WorkspaceRoot,
    old: &str,
    leaf: &str,
) -> Result<OldSpelling, Box<ErrorBody>> {
    let old_abs = root.0.join(old);
    let Some(parent) = old_abs.parent() else {
        return Ok(OldSpelling::OutsideRoot);
    };
    let canon_parent = match parent.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
        Err(e) => return Err(io_to_wire(&e)),
    };
    let root_canon = root.0.canonicalize().map_err(|e| io_to_wire(&e))?;
    let Ok(parent_under_root) = canon_parent.strip_prefix(&root_canon) else {
        return Ok(OldSpelling::OutsideRoot);
    };

    let mut cur = root_canon;
    let mut parts = Vec::new();
    for comp in parent_under_root.components() {
        let std::path::Component::Normal(seg) = comp else {
            return Ok(OldSpelling::OutsideRoot);
        };
        let Some(seg_str) = seg.to_str() else {
            return Ok(OldSpelling::OutsideRoot);
        };
        let meta = std::fs::symlink_metadata(cur.join(seg_str)).map_err(|e| io_to_wire(&e))?;
        let on_disk = exact_entry_name(&cur, seg_str, &meta).map_err(|e| io_to_wire(&e))?;
        cur.push(&on_disk);
        parts.push(on_disk);
    }

    let leaf_meta = match std::fs::symlink_metadata(cur.join(leaf)) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(file_not_found(old)),
        Err(e) => return Err(io_to_wire(&e)),
    };
    let leaf_on_disk = exact_entry_name(&cur, leaf, &leaf_meta).map_err(|e| io_to_wire(&e))?;
    parts.push(leaf_on_disk);
    Ok(OldSpelling::Respelled {
        real: parts.join("/"),
        via_symlink: true,
    })
}

/// The exact on-disk directory entry name for `seg` inside `dir`, matching
/// what `read_dir` yields to the corpus walk. On a case-sensitive directory
/// for an ASCII name, one flipped-case `lstat` proves `seg` is exact in O(1)
/// without listing `dir`.
fn exact_entry_name(dir: &FsPath, seg: &str, meta: &std::fs::Metadata) -> std::io::Result<String> {
    if seg.is_ascii() {
        let Some(flipped) = flip_first_ascii_letter(seg) else {
            return Ok(seg.to_owned());
        };
        match std::fs::symlink_metadata(dir.join(&flipped)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(seg.to_owned()),
            Ok(alt) if !same_inode(meta, &alt) => return Ok(seg.to_owned()),
            Ok(_) | Err(_) => {}
        }
    }

    let mut same_ino_ci: Option<String> = None;
    let mut same_ino_any: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == seg {
            return Ok(seg.to_owned());
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let fold_matches = name_str.eq_ignore_ascii_case(seg)
            || (!seg.is_ascii() && name_str.to_lowercase() == seg.to_lowercase());
        if (entry_ino_matches(&entry, meta) || fold_matches)
            && std::fs::symlink_metadata(entry.path()).is_ok_and(|m| same_inode(&m, meta))
        {
            if fold_matches {
                same_ino_ci = Some(name_str.to_owned());
            } else {
                same_ino_any.push(name_str.to_owned());
            }
        }
    }
    if let Some(found) = same_ino_ci {
        return Ok(found);
    }
    if same_ino_any.len() == 1 {
        return Ok(same_ino_any.remove(0));
    }
    Ok(seg.to_owned())
}

fn flip_first_ascii_letter(s: &str) -> Option<String> {
    let mut bytes = s.as_bytes().to_vec();
    let byte = bytes.iter_mut().find(|b| b.is_ascii_alphabetic())?;
    *byte ^= 0x20;
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn entry_ino_matches(entry: &std::fs::DirEntry, target: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    entry.ino() == target.ino()
}

#[cfg(not(unix))]
fn entry_ino_matches(_entry: &std::fs::DirEntry, _target: &std::fs::Metadata) -> bool {
    false
}

fn file_not_found(path: &str) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::FileNotFound);
    e.path = Some(Path(path.to_owned()));
    e.message = Some(format!(
        "{path} does not exist in this workspace. Nothing was moved."
    ));
    Box::new(e)
}

/// Every file under `dir`, recursively — symlinks counted as files.
fn count_files(dir: &FsPath) -> std::io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            count += count_files(&entry.path())?;
        } else {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &fs::WorkspaceRoot, rel: &str, body: &str) {
        let abs = root.0.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        // A cooperating writer's landing: temp beside, then rename.
        let tmp = abs.with_extension("tmp-test");
        std::fs::write(&tmp, body).unwrap();
        std::fs::rename(&tmp, &abs).unwrap();
    }

    fn read(root: &fs::WorkspaceRoot, rel: &str) -> String {
        std::fs::read_to_string(root.0.join(rel)).unwrap()
    }

    fn corpus(pages: &[(&str, &str)]) -> (tempfile::TempDir, fs::WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(tmp.path().canonicalize().unwrap());
        for (rel, body) in pages {
            write(&root, rel, body);
        }
        (tmp, root)
    }

    fn args(old: &str, new: &str) -> RelocateArgs {
        RelocateArgs {
            old: Path(old.to_owned()),
            new: Path(new.to_owned()),
            immutable: Vec::new(),
            root_names: vec!["wiki".to_owned()],
            dry: false,
        }
    }

    fn staged_temps(root: &fs::WorkspaceRoot) -> usize {
        let mut dirs = vec![root.0.clone()];
        let mut found = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                } else if entry.path().extension().is_some_and(|e| e == "tmp") {
                    found += 1;
                }
            }
        }
        found
    }

    /// Other writers land while the door plans: the lock is free then, and a
    /// page born with a link to OLD, a referrer edited again and OLD itself
    /// edited all come out of the move naming NEW, their own edits kept.
    #[test]
    fn a_link_landed_during_the_plan_is_rewritten() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "first [[a/old]]\n"),
            ("b/still.md", "still [[a/old|kept]]\n"),
        ]);
        let mut plans = 0;
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            plans += 1;
            let lock = fs::WriteLock::acquire(&root).expect("no lock is held while planning");
            write(
                &root,
                "d/born.md",
                "---\nowner: \"[[old]]\"\n---\nsee [[a/old#Old]]\n",
            );
            write(
                &root,
                "b/ref.md",
                "more words, then [[a/old]] twice [[old]]\n",
            );
            write(&root, "a/old.md", "# Old\n\nand [[still]]\n");
            drop(lock);
        })
        .unwrap();
        assert_eq!(
            plans, 1,
            "the lock absorbs changes the plan does not turn on"
        );
        assert!(out.applied);
        assert_eq!(
            read(&root, "d/born.md"),
            "---\nowner: \"[[fresh]]\"\n---\nsee [[c/fresh#Old]]\n"
        );
        assert_eq!(
            read(&root, "b/ref.md"),
            "more words, then [[c/fresh]] twice [[fresh]]\n"
        );
        assert_eq!(read(&root, "b/still.md"), "still [[c/fresh|kept]]\n");
        assert_eq!(read(&root, "c/fresh.md"), "# Old\n\nand [[still]]\n");
        assert!(!root.0.join("a/old.md").exists());
        assert_eq!(out.read_back, Some(out.plan.after), "{:#?}", out.plan);
        assert_eq!(out.plan.after.dangling, 0);
        assert_eq!(staged_temps(&root), 0);
    }

    /// A referrer another writer edited so that it no longer names OLD, or
    /// removed, keeps that writer's result.
    #[test]
    fn a_referrer_that_stops_referring_is_left_as_its_writer_left_it() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "first [[a/old]]\n"),
            ("b/gone.md", "also [[a/old]]\n"),
        ]);
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            write(&root, "b/ref.md", "no link now\n");
            std::fs::remove_file(root.0.join("b/gone.md")).unwrap();
        })
        .unwrap();
        assert_eq!(read(&root, "b/ref.md"), "no link now\n");
        assert!(!root.0.join("b/gone.md").exists());
        assert_eq!(out.plan.rewrites, [] as [FileRewrite; 0]);
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(staged_temps(&root), 0);
    }

    /// A page born during the plan under the name the move is about to mint
    /// makes the bare link ambiguous: the door plans again and refuses, as it
    /// would have with that page there from the start.
    #[test]
    fn a_twin_born_during_the_plan_refuses_the_move() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[old]]\n")]);
        let mut plans = 0;
        let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            plans += 1;
            write(&root, "z/fresh.md", "# Twin\n");
        })
        .unwrap();
        assert_eq!(plans, 1, "the second plan refuses before it stages");
        assert!(!out.applied);
        assert_eq!(out.plan.ambiguous.len(), 1);
        assert_eq!(read(&root, "b/ref.md"), "[[old]]\n");
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(staged_temps(&root), 0);
    }

    /// NEW taken during the plan refuses as NEW occupied, nothing written.
    #[test]
    fn a_destination_taken_during_the_plan_refuses() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
            if step != Step::Planned {
                return;
            }
            write(&root, "c/fresh.md", "# Other\n");
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert_eq!(read(&root, "c/fresh.md"), "# Other\n");
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        assert_eq!(staged_temps(&root), 0);
    }

    /// A directory whose member set never settles ends in the retryable
    /// refusal, with nothing written.
    #[test]
    fn a_corpus_that_never_settles_is_workspace_busy() {
        let (_tmp, root) = corpus(&[("a/one.md", "# One\n"), ("b/ref.md", "[[a/one]]\n")]);
        let mut plans = 0;
        let err = relocate_inner(&root, &args("a", "c"), &mut |step| {
            if step == Step::Planned {
                plans += 1;
                write(&root, &format!("a/more{plans}.md"), "# More\n");
            }
        })
        .unwrap_err();
        assert_eq!(plans, MAX_MOVE_ATTEMPTS);
        assert_eq!(err.code, ErrorCode::WorkspaceBusy);
        let msg = err.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("a/more4.md"),
            "expected workspace_busy to name last discard example path, got: {msg}"
        );
        assert!(root.0.join("a/one.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/one]]\n");
        assert_eq!(staged_temps(&root), 0);
    }

    /// An editor's save, which takes no lock, between the check under the lock
    /// and the first landing: the page and the canvas keep it, and the move
    /// still rewrites their links.
    #[test]
    fn an_outside_save_under_the_landing_is_kept() {
        const CANVAS: &str = "{\"nodes\":[{\"type\":\"text\",\"text\":\"[[old]]\"}]}";
        for saved in ["b/ref.md", "map.canvas"] {
            let (_tmp, root) = corpus(&[
                ("a/old.md", "# Old\n"),
                ("b/ref.md", "[[old]]\n"),
                ("map.canvas", CANVAS),
            ]);
            if saved == "map.canvas" {
                std::fs::remove_file(root.0.join("b/ref.md")).unwrap();
            }
            let mut landings = 0;
            let out = relocate_inner(&root, &args("a/old.md", "c/fresh.md"), &mut |step| {
                if step == Step::Landing {
                    landings += 1;
                    if landings == 1 {
                        let abs = root.0.join(saved);
                        let theirs = std::fs::read_to_string(&abs)
                            .unwrap()
                            .replace("[[old]]", "[[old]] saved by an editor");
                        std::fs::write(abs, theirs).unwrap();
                    }
                }
            })
            .unwrap();
            assert_eq!(landings, 2, "{saved}: the first landing wrote nothing");
            assert!(out.applied);
            let now = read(&root, saved);
            assert!(
                now.contains("[[fresh]] saved by an editor"),
                "{saved}: {now}"
            );
            assert_eq!(staged_temps(&root), 0);
        }
    }

    /// The same save after another page has landed: it is kept, OLD is not
    /// renamed, and the refusal's remedy finishes the move.
    #[test]
    fn a_landing_cut_short_is_finished_by_the_same_move() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                std::fs::write(root.0.join("b/two.md"), "[[a/old]] saved\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(read(&root, "b/two.md"), "[[a/old]] saved\n");
        assert_eq!(staged_temps(&root), 0);

        let out = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "b/two.md"), "[[c/old]] saved\n");
    }

    /// A file an editor puts at NEW between the check and the rename is not
    /// replaced; with it moved away, the same move finishes.
    #[test]
    fn a_file_put_at_new_under_the_landing_is_kept() {
        for referrers in [0, 1] {
            let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/other.md", "# Other\n")]);
            if referrers == 1 {
                write(&root, "b/ref.md", "[[a/old]]\n");
            }
            let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
                if step == Step::Renaming {
                    std::fs::write(root.0.join("c/old.md"), "theirs\n").unwrap();
                }
            })
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath);
            let said = err.message.unwrap();
            assert!(said.contains("Nothing was moved"), "{said}");
            assert_eq!(read(&root, "c/old.md"), "theirs\n");
            assert_eq!(read(&root, "a/old.md"), "# Old\n");
            if referrers == 1 {
                assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
            }

            std::fs::rename(root.0.join("c/old.md"), root.0.join("theirs.md")).unwrap();
            assert!(
                relocate(&root, &args("a/old.md", "c/old.md"))
                    .unwrap()
                    .applied
            );
            assert_eq!(read(&root, "c/old.md"), "# Old\n");
            if referrers == 1 {
                assert_eq!(read(&root, "b/ref.md"), "[[c/old]]\n");
            }
        }
    }

    /// When a referrer was also edited by an outside writer before rollback on
    /// `AlreadyExists`, that edit is kept (never overwritten) and the error
    /// states the count and tells the caller to free NEW with a plain `mv`.
    #[test]
    fn an_unrestorable_taken_new_keeps_outside_save_and_names_plain_mv() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                std::fs::write(root.0.join("c/old.md"), "theirs\n").unwrap();
                std::fs::write(root.0.join("b/ref.md"), "[[c/old]] edited\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let said = err.message.unwrap();
        assert!(said.contains("1 file(s)"), "{said}");
        assert!(said.contains("plain filesystem `mv`"), "{said}");
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]] edited\n");
        assert_eq!(read(&root, "c/old.md"), "theirs\n");
        assert!(root.0.join("a/old.md").exists());
    }

    /// A failure after the rename says that OLD was moved, so nobody retries.
    #[test]
    fn a_failure_after_the_rename_says_old_was_moved() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renamed {
                // Two domain configs refuse every read of the hash domain.
                write(&root, "meridian/domain.md", "---\nversion: 2\n---\n");
                write(&root, "mdfs_config.yaml", "version: 1\n");
            }
        })
        .unwrap_err();
        let said = err.cause.unwrap();
        assert!(said.starts_with("a/old.md was moved to c/old.md"), "{said}");
        assert!(said.contains("two domain configs"), "{said}");
        assert_eq!(read(&root, "c/old.md"), "# Old\n");
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]]\n");
    }

    /// A canvas that gains a link to OLD after the plan read the canvases, one
    /// already there or a new one, comes out of the move naming NEW.
    #[test]
    fn a_canvas_link_landed_during_the_plan_is_rewritten() {
        let canvas = |target: &str| {
            format!(
                "{{\"nodes\":[{{\"id\":\"n\",\"type\":\"file\",\"file\":\"{target}\",\
                 \"x\":0,\"y\":0,\"width\":1,\"height\":1}}],\"edges\":[]}}"
            )
        };
        for late in ["b/there.canvas", "b/new.canvas"] {
            let (_tmp, root) = corpus(&[
                ("a/old.md", "# Old\n"),
                ("b/other.md", "# Other\n"),
                ("b/there.canvas", &canvas("b/other.md")),
            ]);
            let mut written = false;
            let out = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
                if step == Step::Planned && !std::mem::replace(&mut written, true) {
                    write(&root, late, &canvas("a/old.md"));
                }
            })
            .unwrap();
            assert!(out.applied);
            assert_eq!(read(&root, late), canvas("c/old.md"), "{late}");
            assert_eq!(out.read_back, Some(out.plan.after), "{late}");
        }
    }

    /// Card Row 2 (`move.md` §9): when an interrupted move already rewrote
    /// `b/one.md` to `[[c/old]]` before stopping mid-landing, retrying the
    /// same move sees `.meridian/move-in-progress` and preserves `[[c/old]]`
    /// instead of retargeting it to `[[x/c/old]]`; a fresh move without that
    /// marker still rewrites a legitimate `[[c/old]]` pointing to `x/c/old.md`.
    #[test]
    fn a_retry_keeps_links_the_first_run_already_moved() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("x/c/old.md", "# Unrelated\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
        ]);
        relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                std::fs::write(root.0.join("b/two.md"), "[[a/old]] saved\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(jpath.exists());

        let out = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "b/two.md"), "[[c/old]] saved\n");
        assert!(!jpath.exists());

        // Fresh move (no journal): pre-existing `[[c/old]]` names `x/c/old.md`
        // and is rewritten to `[[x/c/old]]`, never silently flipped.
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("x/c/old.md", "# Unrelated\n"),
            ("b/one.md", "[[c/old]]\n"),
        ]);
        let out2 = relocate(&root2, &args("a/old.md", "c/old.md")).unwrap();
        assert!(out2.applied);
        assert_eq!(read(&root2, "b/one.md"), "[[x/c/old]]\n");
    }

    /// The corpus walk follows no symlink: behind one the file is found at its
    /// real path, a link that names NEW dangles, and the census read back says
    /// so, exactly as a read of the whole tree does.
    #[test]
    fn a_move_behind_a_symlink_reads_back_as_dangling() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n\n[[other]]\n"),
            ("b/ref.md", "[[a/old]] [[old]]\n"),
            ("real/other.md", "# Other\n"),
        ]);
        std::os::unix::fs::symlink(root.0.join("real"), root.0.join("link")).unwrap();
        let out = relocate(&root, &args("a/old.md", "link/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "real/old.md"), "# Old\n\n[[other]]\n");
        let census = out.read_back.unwrap();
        assert_ne!(census, out.plan.after);

        let (index, docs, _) = fs::build_corpus(referential_files(&root).unwrap());
        let canvases = canvas_carriers(&root, &fs::Listings::none()).unwrap();
        assert_eq!(census, planner::link_census(&index, &docs, &canvases));
    }

    /// NEW below a file, and NEW whose directory cannot be made: refused with
    /// every referring page as it was.
    #[test]
    fn a_new_that_cannot_have_a_directory_rewrites_nothing() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/file.md", "# File\n"),
            ("b/ref.md", "[[a/old]]\n"),
        ]);
        let err = relocate(&root, &args("a/old.md", "b/file.md/")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(err.message.unwrap().contains("lies below a file"));
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");

        // A link to nothing: free by its `stat`, and no directory can be made
        // through it.
        std::os::unix::fs::symlink("nowhere", root.0.join("gone")).unwrap();
        relocate(&root, &args("a/old.md", "gone/old.md")).unwrap_err();
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        assert_eq!(read(&root, "a/old.md"), "# Old\n");
    }

    /// OLD spelled through a symlinked directory refuses `bad_path` and names
    /// the real path the corpus walk knows it by — never moving the real file
    /// with unrewritten links and a clean read-back. A symlink at the leaf
    /// itself (with real ancestor directories) still moves as a symlink.
    #[test]
    fn a_move_with_old_through_a_symlinked_dir_refuses_naming_real_path() {
        let (_tmp, root) = corpus(&[
            ("real/old.md", "# Old\n"),
            ("real/sub/nested.md", "# Nested\n"),
            ("b/ref.md", "[[real/old]] [[real/sub/nested]]\n"),
        ]);
        std::os::unix::fs::symlink(root.0.join("real"), root.0.join("link")).unwrap();

        let err = relocate(&root, &args("link/old.md", "c/old.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/old.md"), "{msg}");
        assert!(root.0.join("real/old.md").exists());
        assert!(!root.0.join("c/old.md").exists());
        assert_eq!(
            read(&root, "b/ref.md"),
            "[[real/old]] [[real/sub/nested]]\n"
        );

        // Directory OLD through a symlinked ancestor refuses too.
        let err = relocate(&root, &args("link/sub", "c/sub")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/sub"), "{msg}");
        assert!(root.0.join("real/sub/nested.md").exists());
        assert!(!root.0.join("c/sub").exists());

        // A symlinked ancestor pointing outside the workspace refuses without
        // moving the outside file.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("ext.md"), "# Outside\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.0.join("escape")).unwrap();
        let err = relocate(&root, &args("escape/ext.md", "c/ext.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(outside.path().join("ext.md").exists());
        assert!(!root.0.join("c/ext.md").exists());

        // Moving a symlink leaf itself (no symlinked ancestor) still moves the
        // symlink, leaving its target untouched.
        std::os::unix::fs::symlink(root.0.join("real/old.md"), root.0.join("leaf-link")).unwrap();
        let out = relocate(&root, &args("leaf-link", "c/leaf-link")).unwrap();
        assert!(out.applied);
        assert!(
            std::fs::symlink_metadata(root.0.join("c/leaf-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(root.0.join("real/old.md").exists());
    }

    /// OLD spelled in another letter case on a case-insensitive filesystem
    /// refuses `bad_path` and names the on-disk spelling the corpus walk knows
    /// it by; retrying with that spelling rewrites every link cleanly.
    /// Compiled everywhere; runs on any case-insensitive filesystem (macOS
    /// APFS, or Linux ext4/tmpfs with `casefold` + `chattr +F`).
    #[test]
    fn a_move_with_old_in_another_letter_case_refuses_naming_real_path() {
        let (_tmp, root) = corpus(&[
            ("real/old.md", "# Old\n"),
            ("real/sub/nested.md", "# Nested\n"),
            ("b/ref.md", "[[real/old]] [[real/sub/nested]]\n"),
        ]);
        let case_insensitive = std::fs::symlink_metadata(root.0.join("REAL/OLD.MD")).is_ok();
        if !case_insensitive {
            assert!(
                std::env::var_os("MRD_REQUIRE_CASEFOLD").is_none(),
                "MRD_REQUIRE_CASEFOLD is set, but {} is case-sensitive",
                root.0.display()
            );
            return;
        }

        for (wrong, expected) in [
            ("REAL/old.md", "real/old.md"),
            ("real/OLD.MD", "real/old.md"),
            ("Real/Old.md", "real/old.md"),
            ("REAL/sub", "real/sub"),
            ("real/SUB", "real/sub"),
        ] {
            let err = relocate(&root, &args(wrong, "c/moved")).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "wrong={wrong}");
            let msg = err.message.unwrap();
            assert!(msg.contains(expected), "wrong={wrong}: {msg}");
            assert!(root.0.join("real/old.md").exists(), "wrong={wrong}");
            assert!(!root.0.join("c/moved").exists(), "wrong={wrong}");
        }
        assert_eq!(
            read(&root, "b/ref.md"),
            "[[real/old]] [[real/sub/nested]]\n"
        );

        // Respelled as the real on-disk path, the move succeeds and rewrites links.
        let out = relocate(&root, &args("real/old.md", "c/old.md")).unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]] [[real/sub/nested]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);
    }

    /// An ancestor directory replaced by a symlink between admission and the
    /// write lock is refused under the lock before anything is rewritten.
    #[test]
    fn a_symlinked_ancestor_swapped_during_the_plan_refuses_under_lock() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Planned {
                std::fs::rename(root.0.join("a"), root.0.join("real")).unwrap();
                std::os::unix::fs::symlink(root.0.join("real"), root.0.join("a")).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap();
        assert!(msg.contains("real/old.md"), "{msg}");
        assert!(root.0.join("real/old.md").exists());
        assert!(!root.0.join("c/old.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
    }

    /// NEW reached inside OLD through a symlinked directory refuses before
    /// creating subdirectories or rewriting any referring page (EINVAL).
    #[test]
    fn a_new_inside_old_through_a_symlink_rewrites_nothing() {
        let (_tmp, root) = corpus(&[("a/dir/p.md", "# P\n"), ("b/ref.md", "[[a/dir/p]]\n")]);
        std::os::unix::fs::symlink(root.0.join("a/dir"), root.0.join("link")).unwrap();

        for dest in ["link/x", "link/sub/x"] {
            let err = relocate(&root, &args("a/dir", dest)).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "dest={dest}");
            assert!(root.0.join("a/dir/p.md").exists(), "dest={dest}");
            assert!(!root.0.join("a/dir/sub").exists(), "dest={dest}");
            assert_eq!(read(&root, "b/ref.md"), "[[a/dir/p]]\n", "dest={dest}");
        }
    }

    /// A destination on another filesystem (EXDEV) or with an unwritable
    /// parent (EACCES) refuses before rewriting any referring page.
    #[test]
    fn a_cross_device_or_unwritable_destination_rewrites_nothing() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);

        // Cross-device (EXDEV): symlink to a tempdir on /dev/shm when it sits
        // on a different device from `root`.
        if let Ok(other_fs) = tempfile::tempdir_in("/dev/shm") {
            let root_dev = std::fs::metadata(&root.0).unwrap().dev();
            let other_dev = std::fs::metadata(other_fs.path()).unwrap().dev();
            if root_dev != other_dev {
                std::os::unix::fs::symlink(other_fs.path(), root.0.join("other-fs")).unwrap();
                let err = relocate(&root, &args("a/old.md", "other-fs/old.md")).unwrap_err();
                assert_eq!(err.code, ErrorCode::BadPath);
                assert!(root.0.join("a/old.md").exists());
                assert!(!other_fs.path().join("old.md").exists());
                assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
            }
        }

        // Unwritable destination parent (EACCES), when running unprivileged.
        // SAFETY: geteuid is always safe to call.
        if unsafe { libc::geteuid() } != 0 {
            let ro = root.0.join("ro");
            std::fs::create_dir_all(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            let res = relocate(&root, &args("a/old.md", "ro/old.md"));
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(res.is_err(), "unwritable destination must refuse");
            assert!(root.0.join("a/old.md").exists());
            assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        }
    }

    /// When an outside writer takes NEW right before the rename, rolling back
    /// the rewritten referrers keeps freeing NEW with `mrd mv` safe: links
    /// stay on OLD and land on NEW when the move runs again.
    #[test]
    fn freeing_new_with_the_door_keeps_the_links_to_old() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                std::fs::write(root.0.join("c/old.md"), "theirs\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");

        relocate(&root, &args("c/old.md", "theirs.md")).unwrap();
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");

        relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert_eq!(read(&root, "b/ref.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "c/old.md"), "# Old\n");
    }

    /// A directory move whose NEW is taken by a directory at `Step::Renaming`
    /// rolls back its referrers, warns about the into-form if retried while
    /// the directory remains, and converges both ways (retrying directly takes
    /// into-form `c/dir/dir`, or moving the intruder away first lands at
    /// `c/dir`).
    #[test]
    fn a_dir_move_taken_at_new_restores_links_and_converges() {
        // Case 1: retry while the intruder directory still stands at c/dir.
        let (_tmp, root) = corpus(&[("a/dir/p.md", "# P\n"), ("b/ref.md", "[[a/dir/p]]\n")]);
        let err = relocate_inner(&root, &args("a/dir", "c/dir"), &mut |step| {
            if step == Step::Renaming {
                std::fs::create_dir_all(root.0.join("c/dir")).unwrap();
                std::fs::write(root.0.join("c/dir/theirs.md"), "# Theirs\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("into-form") && msg.contains("directory"),
            "expected directory/into-form warning in refusal, got: {msg}"
        );
        assert_eq!(read(&root, "b/ref.md"), "[[a/dir/p]]\n");

        let out = relocate(&root, &args("a/dir", "c/dir")).unwrap();
        assert!(out.applied);
        assert_eq!(out.new, "c/dir/dir");
        assert_eq!(read(&root, "b/ref.md"), "[[c/dir/dir/p]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);

        // Case 2: move the intruder directory away first, then retry lands at c/dir.
        let (_tmp2, root2) = corpus(&[("a/dir/p.md", "# P\n"), ("b/ref.md", "[[a/dir/p]]\n")]);
        let err2 = relocate_inner(&root2, &args("a/dir", "c/dir"), &mut |step| {
            if step == Step::Renaming {
                std::fs::create_dir_all(root2.0.join("c/dir")).unwrap();
                std::fs::write(root2.0.join("c/dir/theirs.md"), "# Theirs\n").unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::BadPath);
        assert_eq!(read(&root2, "b/ref.md"), "[[a/dir/p]]\n");
        std::fs::rename(root2.0.join("c/dir"), root2.0.join("theirs")).unwrap();
        let out2 = relocate(&root2, &args("a/dir", "c/dir")).unwrap();
        assert!(out2.applied);
        assert_eq!(out2.new, "c/dir");
        assert_eq!(read(&root2, "b/ref.md"), "[[c/dir/p]]\n");
        assert_eq!(out2.read_back, Some(out2.plan.after));
        assert_eq!(out2.plan.after.dangling, 0);
    }

    /// A content directory named `meridian` below the root (such as
    /// `inbox/filed/agents/meridian/`) is content, not root attestation
    /// machinery, and moves with its links intact.
    #[test]
    fn a_nested_content_folder_named_meridian_can_be_moved() {
        let (_tmp, root) = corpus(&[
            ("inbox/filed/agents/meridian/note.md", "# Note\n"),
            ("agents/meridian/journal.md", "# J\n"),
            (
                "b/ref.md",
                "[[inbox/filed/agents/meridian/note]] [[agents/meridian/journal]]\n",
            ),
        ]);
        let out = relocate(
            &root,
            &args("inbox/filed/agents/meridian/note.md", "archive/note.md"),
        )
        .unwrap();
        assert!(out.applied);
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);

        let out2 = relocate(&root, &args("agents/meridian", "agents/meridian-old")).unwrap();
        assert!(out2.applied);
        assert_eq!(out2.read_back, Some(out2.plan.after));
        assert_eq!(out2.plan.after.dangling, 0);
        assert_eq!(
            read(&root, "b/ref.md"),
            "[[archive/note]] [[agents/meridian-old/journal]]\n"
        );
    }

    /// `rollback_committed` verifies live bytes on disk: an item that never
    /// landed (live == `pre_image`) is not counted as unrestored, a landed item
    /// is restored, and an item overwritten by an outside writer is untouched
    /// and counted as unrestored.
    #[test]
    fn rollback_committed_verifies_live_bytes_and_skips_unlanded_item() {
        let (_tmp, root) = corpus(&[
            ("unlanded.md", "pre-1\n"),
            ("landed.md", "post-2\n"),
            ("outside.md", "outside-3\n"),
        ]);
        let committed = vec![
            (
                "unlanded.md".to_owned(),
                b"pre-1\n".to_vec(),
                b"post-1\n".to_vec(),
            ),
            (
                "landed.md".to_owned(),
                b"pre-2\n".to_vec(),
                b"post-2\n".to_vec(),
            ),
            (
                "outside.md".to_owned(),
                b"pre-3\n".to_vec(),
                b"post-3\n".to_vec(),
            ),
        ];
        let remaining = rollback_committed(&root, &committed);
        assert_eq!(remaining, 1);
        assert_eq!(read(&root, "unlanded.md"), "pre-1\n");
        assert_eq!(read(&root, "landed.md"), "pre-2\n");
        assert_eq!(read(&root, "outside.md"), "outside-3\n");
    }

    /// On a case-insensitive filesystem, moving `a/dir` into `a/DIR/sub` is
    /// refused before any referrer is rewritten (inode ancestor check).
    #[test]
    fn a_new_inside_old_through_different_case_refuses_before_rewriting() {
        let (_tmp, root) = corpus(&[("a/dir/p.md", "# P\n"), ("b/ref.md", "[[a/dir/p]]\n")]);
        let case_insensitive = std::fs::symlink_metadata(root.0.join("a/DIR")).is_ok();
        if !case_insensitive {
            assert!(
                std::env::var_os("MRD_REQUIRE_CASEFOLD").is_none(),
                "MRD_REQUIRE_CASEFOLD is set, but {} is case-sensitive",
                root.0.display()
            );
            return;
        }
        let err = relocate(&root, &args("a/dir", "a/DIR/sub")).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(root.0.join("a/dir/p.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/dir/p]]\n");
    }

    /// Moving into, out of, or across engine machinery directories (`.git`,
    /// `.meridian`, `meridian`) refuses `bad_path` with nothing moved.
    #[test]
    fn a_move_touching_machinery_directories_refuses() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root.0.join(".meridian")).unwrap();
        std::fs::create_dir_all(root.0.join(".git")).unwrap();
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(root.0.join("meridian/note.md"), "# M\n").unwrap();

        for (old, new) in [
            (".meridian", "x"),
            (".git", "x"),
            ("meridian/note.md", "x.md"),
            ("a/old.md", ".meridian/old.md"),
            ("a/old.md", ".git/old.md"),
            ("a/old.md", "meridian/old.md"),
            ("a/old.md", ".GIT/old.md"),
            ("a/old.md", "sub/.meridian/old.md"),
        ] {
            let err = relocate(&root, &args(old, new)).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "{old} -> {new}");
        }
        assert!(root.0.join(".meridian").is_dir());
        assert!(root.0.join(".git").is_dir());
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
    }

    /// A case-only rename (`a/Foo.md -> a/foo.md` and `DirA -> dira`) works on
    /// a case-insensitive filesystem and actually updates the on-disk casing,
    /// while keeping all links green; a hard link on a case-sensitive disk is
    /// still refused as occupied.
    #[test]
    fn a_case_only_rename_changes_case_and_keeps_links() {
        let (_tmp, root) = corpus(&[
            ("a/Foo.md", "# Foo\n"),
            ("DirA/p.md", "# P\n"),
            ("b/ref.md", "[[a/Foo]] [[Foo]] [[DirA/p]]\n"),
        ]);
        let case_insensitive = std::fs::symlink_metadata(root.0.join("a/foo.md")).is_ok();
        if !case_insensitive {
            assert!(
                std::env::var_os("MRD_REQUIRE_CASEFOLD").is_none(),
                "MRD_REQUIRE_CASEFOLD is set, but {} is case-sensitive",
                root.0.display()
            );
            // On a case-sensitive disk, a hard link at `a/foo.md` shares the
            // inode with `a/Foo.md` and must still be refused as occupied.
            std::fs::hard_link(root.0.join("a/Foo.md"), root.0.join("a/foo.md")).unwrap();
            let err = relocate(&root, &args("a/Foo.md", "a/foo.md")).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath);
            return;
        }

        // File case-only rename.
        let out = relocate(&root, &args("a/Foo.md", "a/foo.md")).unwrap();
        assert!(out.applied);
        let a_names: Vec<String> = std::fs::read_dir(root.0.join("a"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(a_names.iter().any(|n| n == "foo.md"), "{a_names:?}");
        assert!(!a_names.iter().any(|n| n == "Foo.md"), "{a_names:?}");
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);

        // Directory case-only rename (`DirA -> dira` must not take into-form).
        let out = relocate(&root, &args("DirA", "dira")).unwrap();
        assert!(out.applied);
        assert_eq!(out.new, "dira");
        let root_names: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(root_names.iter().any(|n| n == "dira"), "{root_names:?}");
        assert!(!root_names.iter().any(|n| n == "DirA"), "{root_names:?}");
        assert!(root.0.join("dira/p.md").exists());
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);
    }

    /// On the two-step case-only rename path, if an outside writer occupies
    /// both NEW and OLD between step 1 and step 2, `rename_case_only_two_step`
    /// returns `Stranded` naming the temp file that holds OLD's bytes.
    #[test]
    fn rename_case_only_two_step_reports_temp_path_when_restore_fails() {
        let (_tmp, root) = corpus(&[("a/Foo.md", "# Foo\n")]);
        let old_abs = root.0.join("a/Foo.md");
        let new_abs = root.0.join("a/foo.md");
        let err = rename_case_only_two_step(&old_abs, &new_abs, &mut |_tmp_path| {
            std::fs::write(&new_abs, "intruder-new\n").unwrap();
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&old_abs)
                .and_then(|mut f| Write::write_all(&mut f, b"intruder-old\n"));
        })
        .unwrap_err();
        match err {
            CaseRenameErr::Stranded { tmp, .. } => {
                assert!(tmp.exists(), "stranded temp path should hold OLD's bytes");
                assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "# Foo\n");
            }
            CaseRenameErr::Io(e) => panic!("expected CaseRenameErr::Stranded, got Io({e})"),
        }
    }

    /// PR #631 R2 P1 #1 (`relocate.rs:71`): a FIFO or symlink at the move
    /// journal path (entry file or journal directory) must never hang
    /// reads/writes or overwrite the symlink's target.
    #[cfg(unix)]
    #[test]
    fn move_journal_fifo_does_not_block_and_symlink_does_not_overwrite_target() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root.0.join(MOVE_JOURNAL_DIR)).unwrap();

        // 1. Symlink at journal entry path: atomic rename replaces the symlink
        //    without opening or clobbering victim.
        let victim = root.0.join("victim.txt");
        std::fs::write(&victim, "keep me\n").unwrap();
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/new.md"));
        std::os::unix::fs::symlink(&victim, &jpath).unwrap();
        let out = relocate(&root, &args("a/old.md", "c/new.md")).unwrap();
        assert!(out.applied);
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep me\n",
            "journal write followed symlink and overwrote victim"
        );

        // 2. Symlink at journal directory itself: write refuses before touching
        //    any referrer or victim.
        let (_tmp_s, root_s) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root_s.0.join(".meridian")).unwrap();
        let victim_dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(victim_dir.path(), root_s.0.join(MOVE_JOURNAL_DIR)).unwrap();
        let err = relocate(&root_s, &args("a/old.md", "c/new.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root_s, "b/ref.md"), "[[a/old]]\n");
        assert!(
            std::fs::read_dir(victim_dir.path())
                .unwrap()
                .next()
                .is_none()
        );

        // 3. FIFO at journal entry path: --dry and real run must not hang.
        let (_tmp2, root2) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root2.0.join(MOVE_JOURNAL_DIR)).unwrap();
        let fifo = root2.0.join(move_journal_rel("a/old.md", "c/new.md"));
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let root2_clone = fs::WorkspaceRoot(root2.0.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut dry = args("a/old.md", "c/new.md");
            dry.dry = true;
            let _ = relocate(&root2_clone, &dry);
            let res = relocate(&root2_clone, &args("a/old.md", "c/new.md"));
            let _ = tx.send(res.is_ok());
        });
        let ok = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("relocate hung on FIFO move journal");
        assert!(ok);
    }

    /// PR #631 R2 P1 #2 (`relocate.rs:82`): if the move journal cannot be
    /// durably written, `land()` must abort BEFORE committing any referrer.
    #[test]
    fn unwritable_move_journal_aborts_before_rewriting_referrers() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        // Put a directory at the entry path so atomic rename fails with EISDIR
        // (works even as root).
        std::fs::create_dir_all(root.0.join(move_journal_rel("a/old.md", "c/new.md"))).unwrap();
        let err = relocate(&root, &args("a/old.md", "c/new.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
    }

    /// PR #631 R2 P1 #3 (`relocate.rs:741`): an unrelated move between an
    /// interrupted move and its retry, or a second failed retry of the same
    /// move, must not wipe the first move's recovery journal.
    #[test]
    fn unrelated_move_and_failed_retry_preserve_interrupted_journal() {
        // Case A: unrelated move between interrupted run 1 and retry run 2.
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");

        // Unrelated move runs and succeeds.
        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);

        // Retry of a/old.md -> c/old.md must still keep b/one.md on [[c/old]].
        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");

        // Case B: resuming retry fails at rename (kept == 0 rollback), then
        // third attempt succeeds and must still keep b/one.md on [[c/old]].
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err1 = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/two.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        assert_eq!(read(&root2, "b/one.md"), "[[c/old]]\n");

        // Second attempt fails at rename because an intruder took c/old.md
        // (b/two.md rolls back so kept == 0 on this attempt, yet b/one.md from
        // run 1 still names [[c/old]]).
        let err2 = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                write(&root2, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::BadPath);
        std::fs::remove_file(root2.0.join("c/old.md")).unwrap();

        let run3 = relocate(&root2, &args("a/old.md", "c/old.md")).unwrap();
        assert!(run3.applied);
        assert_eq!(read(&root2, "b/one.md"), "[[c/old]]\n");
    }

    /// PR #631 R2 P1 #4 (`relocate.rs:142`): if a journal appears between
    /// off-lock planning and acquiring `write.lock`, the move must detect the
    /// mismatch under `write.lock` and replan with the live journal state.
    #[test]
    fn stale_resuming_flag_replans_when_journal_appears_before_lock() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let mut ran_inner = false;
        let out = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Planned && !ran_inner {
                ran_inner = true;
                // Concurrent move commits b/one.md and conflicts on b/two.md.
                let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |s| {
                    if s == Step::Landing {
                        write(&root, "b/two.md", "[[a/old]]\n\n# Outside\n");
                    }
                })
                .unwrap_err();
                assert_eq!(err.code, ErrorCode::IoError);
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
    }

    /// PR #631 R2 P2 #1 (`relocate.rs:744`): (1) disambiguation-only rewrites
    /// (`b/two.md`: `[[c/old]] -> [[x/c/old]]`) commit ahead of `OLD -> NEW`
    /// rewrites, so an outside edit on `b/two.md` at `Step::Landing` replans
    /// cleanly with zero partial writes; (2) when an earlier run committed
    /// `b/one.md` (`[[a/old]] -> [[c/old]]`) and aborted on `b/three.md`, a
    /// legitimate `[[c/old]]` in another file `b/two.md` (not in the journal's
    /// `paths`) is still disambiguated to `[[x/c/old]]` on retry while
    /// `b/one.md` stays on `[[c/old]]`.
    #[test]
    fn interrupted_move_still_disambiguates_uncommitted_legitimate_new_link() {
        // Sub-case 1: disambiguation file conflicts at Step::Landing ->
        // committed ahead of NEW rewrites (landed == 0), so it replans cleanly.
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let mut edited = false;
        let out = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing && !edited {
                edited = true;
                write(&root, "b/two.md", "[[c/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert!(
            read(&root, "b/two.md").starts_with("[[x/c/old]]"),
            "b/two.md must stay on x/c/old.md: {}",
            read(&root, "b/two.md")
        );

        // Sub-case 2: interrupted run 1 commits b/one.md and aborts on
        // b/three.md; an unrecorded file b/two.md holding legitimate [[c/old]]
        // is still disambiguated to [[x/c/old]] on retry.
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/three.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/three.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root2, "b/one.md"), "[[c/old]]\n");

        write(&root2, "b/two.md", "[[c/old]]\n");
        let retry = relocate(&root2, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root2, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root2, "b/two.md"), "[[x/c/old]]\n");
        assert!(read(&root2, "b/three.md").starts_with("[[c/old]]"));
    }

    /// PR #631 R2 P2 #2 / R4 P1 #2: an abandoned journal whose OLD was removed
    /// (pruned on the next move) or whose NEW already exists does not cause a
    /// later fresh move of `(old, new)` to skip disambiguating `[[c/old]]`.
    #[test]
    fn stale_journal_pruned_when_old_removed_or_new_created() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old 1\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);

        // Abandon the interrupted move by deleting a/old.md; an intervening
        // unrelated move prunes the stale journal.
        std::fs::remove_file(root.0.join("a/old.md")).unwrap();
        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);
        assert!(
            !root
                .0
                .join(move_journal_rel("a/old.md", "c/old.md"))
                .exists(),
            "stale journal must be pruned after OLD is deleted"
        );

        // Later a brand new a/old.md is created and moved to c/old.md; b/one.md
        // holds a legitimate link to x/c/old.md and must be disambiguated.
        write(&root, "a/old.md", "# Brand new old\n");
        write(&root, "b/one.md", "[[c/old]]\n");
        write(&root, "b/two.md", "# Unrelated\n");

        let fresh = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(fresh.applied);
        assert_eq!(read(&root, "b/one.md"), "[[x/c/old]]\n");
    }

    /// PR #631 R3 P1 #1 (`relocate.rs:1007`): when OLD itself is in
    /// `plan.rewrites` (self-link), committing or rolling back OLD gives it a
    /// new inode; neither an intervening unrelated move (pruning) nor retry may
    /// discard the active move journal — under write conflict, partial rollback,
    /// or crash right after committing OLD + a referrer.
    #[test]
    fn interrupted_move_rewriting_old_itself_preserves_journal_on_retry() {
        // Case A: OLD commits (new inode I_2) + b/one.md commits, then b/two.md
        // hits write conflict; an intervening unrelated move runs pruning;
        // retry must keep both b/one.md and OLD on [[c/old]].
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n[[a/old#Old]]\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");

        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "c/old.md"), "# Old\n[[c/old#Old]]\n");

        // Case B: simulated SIGKILL after OLD commits (inode I_2) and b/one.md
        // commits — only the pre-commit journal is on disk.
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old\n[[a/old#Old]]\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let jpath2 = root2.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err2 = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath2).unwrap();
                // Append in-place so a/old.md keeps its committed inode I_2 and
                // rollback leaves both a/old.md and b/one.md committed.
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root2.0.join("a/old.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root2.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root2, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::BadPath);
        std::fs::remove_file(root2.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath2.parent().unwrap()).unwrap();
        std::fs::write(&jpath2, &pre_commit_journal).unwrap();

        let retry2 = relocate(&root2, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry2.applied);
        assert!(
            read(&root2, "b/one.md").starts_with("[[c/old]]"),
            "b/one.md retargeted after crash: {}",
            read(&root2, "b/one.md")
        );
        assert!(
            read(&root2, "c/old.md").contains("[[c/old#Old]]"),
            "c/old.md retargeted after crash: {}",
            read(&root2, "c/old.md")
        );

        // Case C: rename fails, OLD rolls back to a third inode I_3 while
        // b/one.md cannot roll back; retry must still keep b/one.md on [[c/old]].
        let (_tmp3, root3) = corpus(&[
            ("a/old.md", "# Old\n[[a/old#Old]]\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err3 = relocate_inner(&root3, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root3.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root3, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err3.code, ErrorCode::BadPath);
        std::fs::remove_file(root3.0.join("c/old.md")).unwrap();

        let retry3 = relocate(&root3, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry3.applied);
        assert!(
            read(&root3, "b/one.md").starts_with("[[c/old]]"),
            "b/one.md retargeted after OLD rollback: {}",
            read(&root3, "b/one.md")
        );
    }

    /// PR #631 R3 P1 #2 (`relocate.rs:1018`): if a move crashes after writing
    /// the pre-commit journal and committing `b/one.md`, before mixed file
    /// `b/mixed.md` (carrying both `[[a/old]]` and legitimate `[[c/old]]` to
    /// `x/c/old.md`) commits, retry must still disambiguate `b/mixed.md`'s
    /// legitimate `[[c/old]]` to `[[x/c/old]]` while keeping `b/one.md` on
    /// `[[c/old]]`.
    #[test]
    fn uncommitted_mixed_file_in_journal_still_disambiguates_on_retry() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/mixed.md", "[[a/old]] and [[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath).unwrap();
                // Keep b/one.md committed while letting b/mixed.md roll back to
                // its exact untouched pre-image, then restore the pre-commit
                // journal to reproduce SIGKILL before b/mixed.md committed.
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        assert_eq!(read(&root, "b/mixed.md"), "[[a/old]] and [[c/old]]\n");
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &pre_commit_journal).unwrap();

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert!(
            read(&root, "b/one.md").starts_with("[[c/old]]"),
            "b/one.md must stay on [[c/old]]: {}",
            read(&root, "b/one.md")
        );
        assert_eq!(
            read(&root, "b/mixed.md"),
            "[[c/old]] and [[x/c/old]]\n",
            "uncommitted mixed file must still disambiguate its legitimate [[c/old]]"
        );
    }

    /// PR #631 R3 P2 (`relocate.rs:140`): a non-absence I/O error reading the
    /// move journal (e.g. `EISDIR`) must abort even when `new_items` is empty,
    /// never silently falling back to fresh-move semantics and retargeting
    /// already-rewritten `[[c/old]]` links to `[[x/c/old]]`.
    #[test]
    fn unreadable_move_journal_aborts_resuming_retry() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        std::fs::create_dir_all(root.0.join(move_journal_rel("a/old.md", "c/old.md"))).unwrap();
        let err = relocate(&root, &args("a/old.md", "c/old.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert!(root.0.join("a/old.md").exists());
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
    }

    /// On a quiet tree, `move.verify` under `write.lock` uses the vouched
    /// watcher barrier and runs zero whole-tree sweeps or member stats.
    #[test]
    fn move_verify_runs_zero_tree_stats_under_lock_on_quiet_tree() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "[[a/old]]\n"),
            ("c/other.md", "# Other\n"),
        ]);
        let mut obs = VerifyObservation::default();
        let out = relocate_inner_observed(
            &root,
            &args("a/old.md", "d/new.md"),
            &mut |_| {},
            Some(&mut obs),
        )
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[d/new]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert_eq!(obs.sweeps_under_lock, 0);
            assert_eq!(obs.member_stats_under_lock, 0);
        }
    }

    /// When a single referring page changes between `move.plan` and
    /// `write.lock`, `move.verify` refreshes only that dirty path from the
    /// watcher without running a whole-tree stat sweep under the lock.
    #[test]
    fn move_verify_runs_zero_tree_stats_under_lock_on_single_concurrent_edit() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "# No link yet\n"),
            ("c/other.md", "# Other\n"),
        ]);
        let mut fired = false;
        let mut obs = VerifyObservation::default();
        let out = relocate_inner_observed(
            &root,
            &args("a/old.md", "d/new.md"),
            &mut |step| {
                if step == Step::Planned && !fired {
                    fired = true;
                    write(&root, "b/ref.md", "# Late link\n\n[[a/old]]\n");
                }
            },
            Some(&mut obs),
        )
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "# Late link\n\n[[d/new]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert_eq!(obs.sweeps_under_lock, 0);
            assert_eq!(obs.member_stats_under_lock, 0);
        }
    }

    /// When more than `MAX_DRIFT_FILES` pages change during planning, the
    /// watcher signals an immediate replan without running a stat sweep under
    /// `write.lock`, and the next attempt succeeds with zero sweeps under lock.
    #[test]
    fn move_verify_replans_without_stat_sweep_when_over_drift_limit() {
        let mut files: Vec<(String, String)> = vec![
            ("a/old.md".into(), "# Old\n".into()),
            ("b/ref.md".into(), "[[a/old]]\n".into()),
        ];
        for i in 0..=(MAX_DRIFT_FILES + 2) {
            files.push((format!("noise/n{i}.md"), format!("# N{i}\n")));
        }
        let pairs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let (_tmp, root) = corpus(&pairs);
        let mut fired = false;
        let mut obs = VerifyObservation::default();
        let out = relocate_inner_observed(
            &root,
            &args("a/old.md", "d/new.md"),
            &mut |step| {
                if step == Step::Planned && !fired {
                    fired = true;
                    for i in 0..=(MAX_DRIFT_FILES + 1) {
                        write(
                            &root,
                            &format!("noise/n{i}.md"),
                            &format!("# Updated {i}\n"),
                        );
                    }
                }
            },
            Some(&mut obs),
        )
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[d/new]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert_eq!(obs.sweeps_under_lock, 0);
            assert_eq!(obs.member_stats_under_lock, 0);
        }
    }

    /// In fallback mode (e.g. directory doubt or unordered watcher), touching
    /// more than `MAX_DRIFT_FILES` pages without changing their bytes still
    /// succeeds on the final attempt instead of failing `workspace_busy`.
    #[test]
    fn fallback_with_over_drift_touched_unchanged_files_succeeds() {
        let mut files: Vec<(String, String)> = vec![
            ("a/old.md".into(), "# Old\n".into()),
            ("b/ref.md".into(), "[[a/old]]\n".into()),
        ];
        for i in 0..=(MAX_DRIFT_FILES + 2) {
            files.push((format!("noise/n{i}.md"), format!("# N{i}\n")));
        }
        let pairs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let (_tmp, root) = corpus(&pairs);
        let mut attempt = 0usize;
        let out = relocate_inner(&root, &args("a/old.md", "d/new.md"), &mut |step| {
            if step == Step::Planned {
                attempt += 1;
                // Force WindowStatus::Doubt (directory creation) on every
                // attempt so `verify_under_lock` takes the stat-sweep
                // fallback, and rewrite >MAX_DRIFT_FILES files with
                // identical bytes (new inode/mtime, zero digest moves).
                std::fs::create_dir_all(root.0.join(format!("doubt/d{attempt}"))).unwrap();
                for i in 0..=(MAX_DRIFT_FILES + 1) {
                    write(&root, &format!("noise/n{i}.md"), &format!("# N{i}\n"));
                }
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[d/new]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
    }

    /// Card Row 5: another writer touching a canvas (or completing a second
    /// move) right after `drop(flock)` must not taint this move's read-back
    /// census, because canvases are captured under `write.lock`.
    #[test]
    fn canvas_edit_after_lock_release_does_not_fail_census() {
        const CANVAS: &str = "{\"nodes\":[{\"type\":\"file\",\"file\":\"p.md\"}]}";
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("p.md", "# P\n"),
            ("b/ref.md", "[[a/old]]\n"),
            ("map.canvas", CANVAS),
        ]);
        let out = relocate_inner(&root, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::Released {
                std::fs::rename(root.0.join("p.md"), root.0.join("q.md")).unwrap();
                write(
                    &root,
                    "map.canvas",
                    "{\"nodes\":[{\"type\":\"file\",\"file\":\"q.md\"}]}",
                );
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(out.read_back, Some(out.plan.after));
        assert_eq!(out.plan.after.dangling, 0);
    }

    /// Card Row 6 + P3 staged temps: if another writer renames a referrer's
    /// directory before `Staged::of` (or after staging, before landing), the
    /// door replans cleanly instead of returning a bare `file_not_found` and
    /// leaves zero orphan `.tmp` files anywhere in the tree.
    #[test]
    fn referrer_directory_moved_during_staging_or_plan_replans_and_leaves_no_temps() {
        // Case 1: directory moved right before `Staged::of`.
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let mut moved = false;
        let out = relocate_inner(&root, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::BeforeStage && !moved {
                moved = true;
                std::fs::rename(root.0.join("b"), root.0.join("d")).unwrap();
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "d/ref.md"), "[[c/new]]\n");
        assert_eq!(staged_temps(&root), 0);

        // Case 2: directory moved right after `Staged::of` (temp lives in
        // `.meridian/staging/`, so moving `b -> d` never carries a temp away).
        let (_tmp2, root2) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let mut moved2 = false;
        let out2 = relocate_inner(&root2, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::Planned && !moved2 {
                moved2 = true;
                std::fs::rename(root2.0.join("b"), root2.0.join("d")).unwrap();
            }
        })
        .unwrap();
        assert!(out2.applied);
        assert_eq!(read(&root2, "d/ref.md"), "[[c/new]]\n");
        assert_eq!(staged_temps(&root2), 0);
    }

    /// PR #619 R2 advisory P2: on Linux with `MoveWatch` active (no directory
    /// doubt), repeatedly touching >`MAX_DRIFT_FILES` pages with identical
    /// bytes on every attempt still succeeds on `is_last_attempt` rather than
    /// returning `WorkspaceBusy`.
    #[test]
    fn ordered_replan_with_over_drift_touched_unchanged_files_succeeds() {
        let mut files: Vec<(String, String)> = vec![
            ("a/old.md".into(), "# Old\n".into()),
            ("b/ref.md".into(), "[[a/old]]\n".into()),
        ];
        for i in 0..=(MAX_DRIFT_FILES + 2) {
            files.push((format!("noise/n{i}.md"), format!("# N{i}\n")));
        }
        let pairs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let (_tmp, root) = corpus(&pairs);
        let out = relocate_inner(&root, &args("a/old.md", "d/new.md"), &mut |step| {
            if step == Step::Planned {
                for i in 0..=(MAX_DRIFT_FILES + 1) {
                    write(&root, &format!("noise/n{i}.md"), &format!("# N{i}\n"));
                }
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(read(&root, "b/ref.md"), "[[d/new]]\n");
        assert_eq!(out.read_back, Some(out.plan.after));
    }

    /// Card Row 12 door test: a page born at `Step::Planned` carrying a
    /// `meridian-lock` pin to OLD has its `object:` repointed under lock.
    #[test]
    fn a_pin_on_old_born_during_the_plan_is_repointed() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let mut fired = false;
        let out = relocate_inner(&root, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::Planned && !fired {
                fired = true;
                let mut l = lock::Lock::new();
                l.upsert_pin(lock::PinEntry::new(
                    "a/old",
                    "9ae3f1deadbeef",
                    lock::Selector::Path(vec!["Old".to_owned()]),
                    "fp1.span2.b3.a8222f5a",
                ));
                write(
                    &root,
                    "pinner/pin.md",
                    &format!("# Pin\n\n{}\n", lock::render(&l)),
                );
            }
        })
        .unwrap();
        assert!(out.applied);
        assert!(
            read(&root, "pinner/pin.md").contains("object: \"[[c/new]]\""),
            "late pinner must be repointed: {}",
            read(&root, "pinner/pin.md")
        );
        assert_eq!(out.read_back, Some(out.plan.after));
    }

    /// Card Row 8 (`--dry` via `moving_root`) + dead-PID temp sweep.
    #[test]
    fn dry_run_and_dead_pid_staging_sweep_work() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let mut dry_args = args("a/old.md", "c/new.md");
        dry_args.dry = true;
        let dry_out = relocate(&root, &dry_args).unwrap();
        assert!(dry_out.dry);
        assert!(!dry_out.applied);
        assert_eq!(dry_out.plan.rewrites.len(), 1);
        assert_eq!(dry_out.plan.after.dangling, 0);

        // Plant a dead-PID temp in `.meridian/staging/` and verify a real move
        // sweeps it while leaving zero temps behind.
        let staging = root.0.join(STAGING_DIR);
        std::fs::create_dir_all(&staging).unwrap();
        let dead = staging.join(".orphan.md.999999999.1700000000000.0.tmp");
        std::fs::write(&dead, "stale").unwrap();
        let out = relocate(&root, &args("a/old.md", "c/new.md")).unwrap();
        assert!(out.applied);
        assert!(!dead.exists(), "dead-PID staged temp should be swept");
        assert_eq!(staged_temps(&root), 0);
    }

    /// Review Round 4 P1 (`relocate.rs:1111`): `probe_rename_possible` must not
    /// self-collide with `EEXIST` when OLD's parent and NEW's parent alias the
    /// same directory through a symlink or letter case.
    #[cfg(unix)]
    #[test]
    fn probe_rename_possible_allows_aliased_old_and_new_parents() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::os::unix::fs::symlink(root.0.join("a"), root.0.join("link")).unwrap();
        probe_rename_possible(&root.0.join("a/old.md"), &root.0.join("link/new.md"))
            .expect("probe_rename_possible must not self-collide on aliased parent");
    }

    /// Review Round 4 P1 (`relocate.rs:990-1010`): `is_case_only_rename` must
    /// require case-folding equality of leaf names so a sibling hard link with
    /// another name (`a/Bar.md` linked to `a/Foo.md`) is refused as occupied.
    #[test]
    fn is_case_only_rename_rejects_sibling_hard_link_with_different_name() {
        let (_tmp, root) = corpus(&[("a/Foo.md", "# Foo\n"), ("b/ref.md", "[[a/Foo]]\n")]);
        std::fs::hard_link(root.0.join("a/Foo.md"), root.0.join("a/Bar.md")).unwrap();
        let old_abs = root.0.join("a/Foo.md");
        let bar_meta = std::fs::symlink_metadata(root.0.join("a/Bar.md")).unwrap();
        let old_meta = std::fs::symlink_metadata(&old_abs).unwrap();
        // Directly assert `is_case_only_rename` returns false when `new_abs`
        // has a different leaf name (`bar.md` vs `Foo.md`), even though
        // `bar.md` does not appear verbatim in `read_dir` and shares the inode.
        assert!(!is_case_only_rename(
            &old_abs,
            &root.0.join("a/bar.md"),
            &old_meta,
            &bar_meta,
        ));
        // On a case-insensitive filesystem, also verify the full door refuses.
        if std::fs::symlink_metadata(root.0.join("a/foo.md")).is_ok() {
            let err = relocate(&root, &args("a/Foo.md", "a/bar.md")).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath);
            assert_eq!(read(&root, "b/ref.md"), "[[a/Foo]]\n");
        }
    }

    /// Review Round 4 P1 (`relocate.rs:718`): when the very first referrer
    /// fails to commit with a non-conflict I/O error (e.g. replaced by a FIFO
    /// before commit), `land()` must NOT count that unlanded item as committed
    /// or claim `"already name NEW"`.
    #[cfg(unix)]
    #[test]
    fn unlanded_commit_failure_does_not_claim_files_name_new() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        let err = relocate_inner(&root, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::Landing {
                let p = root.0.join("b/ref.md");
                std::fs::remove_file(&p).unwrap();
                let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        let msg = err.message.unwrap_or_default();
        assert!(
            !msg.contains("already name"),
            "zero files landed, yet error claimed files already name NEW: {msg}"
        );
        assert!(root.0.join("a/old.md").exists());
    }

    /// Card Row 13 (`move.md` §2): moving a corpus member to a NEW path
    /// outside the hash domain (dot-segment `.archive/`, non-`.md`, or
    /// `meridian/domain.md` custom-ignore) must refuse `bad_path` before
    /// writing anything — identically on `--dry` and real runs — while moving
    /// a non-member asset (`.png`) still succeeds.
    #[test]
    fn move_corpus_member_outside_hash_domain_refuses_before_writing() {
        let (_tmp, root) = corpus(&[
            ("notes/old.md", "# Old\n"),
            ("b/ref.md", "[[notes/old]]\n"),
            ("meridian/domain.md", "---\nignore:\n  - ignored/**\n---\n"),
        ]);
        write(&root, "img/pic.png", "PNGDATA");

        for dst in [".archive/old.md", "notes/old.txt", "ignored/old.md"] {
            let mut dry = args("notes/old.md", dst);
            dry.dry = true;
            let err_dry = relocate(&root, &dry).unwrap_err();
            assert_eq!(
                err_dry.code,
                ErrorCode::BadPath,
                "dry dst={dst}: {err_dry:?}"
            );

            let err = relocate(&root, &args("notes/old.md", dst)).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "real dst={dst}: {err:?}");
            assert!(root.0.join("notes/old.md").exists());
            assert_eq!(read(&root, "b/ref.md"), "[[notes/old]]\n");
        }

        // Moving a non-member asset (not in the hash domain) still succeeds.
        let out = relocate(&root, &args("img/pic.png", "img/moved.png")).unwrap();
        assert!(out.applied);
        assert!(root.0.join("img/moved.png").exists());
    }

    /// Review Round 4 P1 (`relocate.rs:257`): an existing ancestor of NEW
    /// spelled in another letter case on a case-insensitive filesystem refuses
    /// `bad_path` naming the on-disk spelling (protecting `--immutable` and
    /// canvas/lock paths).
    #[test]
    fn new_ancestor_wrong_case_refuses_naming_real_path() {
        let (_tmp, root) = corpus(&[("a/keep.md", "# Keep\n"), ("b/note.md", "# Note\n")]);
        if std::fs::symlink_metadata(root.0.join("A")).is_err() {
            return; // case-insensitive filesystem required
        }
        let mut imm = args("b/note.md", "A/note.md");
        imm.immutable = vec!["a".to_owned()];
        let err = relocate(&root, &imm).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let msg = err.message.unwrap_or_default();
        assert!(msg.contains("a/note.md"), "{msg}");
        assert!(root.0.join("b/note.md").exists());
        assert!(!root.0.join("a/note.md").exists());
    }

    /// Review Round 4 P1 (`relocate.rs:305`, `move.md` §1/§2/§6): a symlinked
    /// NEW parent must never escape the workspace root, land inside an engine
    /// machinery directory (`.git`, `.meridian`, `meridian`), or enter an
    /// `--immutable` prefix — neither at admission, via missing nested
    /// subdirectories, via into-form, nor after a TOCTOU swap before
    /// `write.lock`.
    #[cfg(unix)]
    #[test]
    fn new_through_symlink_cannot_escape_root_or_enter_machinery_or_immutable() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "[[a/old]]\n"),
            ("frozen/keep.md", "# Frozen\n"),
        ]);
        std::fs::create_dir_all(root.0.join(".git")).unwrap();
        std::fs::create_dir_all(root.0.join(".meridian")).unwrap();
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();

        let outside = tempfile::tempdir_in(root.0.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.0.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.0.join(".git"), root.0.join("to_git")).unwrap();
        std::os::unix::fs::symlink(root.0.join(".meridian"), root.0.join("to_dot_meridian"))
            .unwrap();
        std::os::unix::fs::symlink(root.0.join("meridian"), root.0.join("to_meridian")).unwrap();
        std::os::unix::fs::symlink(root.0.join("frozen"), root.0.join("to_frozen")).unwrap();
        std::os::unix::fs::symlink(&root.0, root.0.join("to_root")).unwrap();

        // 1. Escape workspace root (direct and with missing subdir).
        for dst in ["escape/old.md", "escape/sub/old.md", "escape"] {
            let err = relocate(&root, &args("a/old.md", dst)).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "dst={dst}: {err:?}");
            assert!(root.0.join("a/old.md").exists());
            assert!(!outside.path().join("old.md").exists());
            assert!(!outside.path().join("sub").exists());
            assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        }

        // 2. Enter machinery directories via symlink (direct, into-form, and
        //    through a symlink to workspace root).
        for dst in [
            "to_git/old.md",
            "to_git",
            "to_dot_meridian/old.md",
            "to_meridian/old.md",
            "to_root/meridian/old.md",
            "to_root/.git/sub/old.md",
        ] {
            let err = relocate(&root, &args("a/old.md", dst)).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "dst={dst}: {err:?}");
            assert!(root.0.join("a/old.md").exists());
            assert!(!root.0.join(".git/old.md").exists());
            assert!(!root.0.join(".meridian/old.md").exists());
            assert!(!root.0.join("meridian/old.md").exists());
            assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        }

        // 3. Bypass --immutable via symlink (direct, into-form, and via root
        //    symlink).
        for dst in ["to_frozen/old.md", "to_frozen", "to_root/frozen/sub/old.md"] {
            let mut a = args("a/old.md", dst);
            a.immutable = vec!["frozen".to_owned()];
            let err = relocate(&root, &a).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadPath, "dst={dst}: {err:?}");
            assert!(root.0.join("a/old.md").exists());
            assert!(!root.0.join("frozen/old.md").exists());
            assert!(!root.0.join("frozen/sub").exists());
            assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
        }

        // 4. TOCTOU: legitimate parent swapped for an escape symlink between
        //    planning and write.lock is refused before any referrer lands.
        std::fs::create_dir_all(root.0.join("swap")).unwrap();
        let err = relocate_inner(&root, &args("a/old.md", "swap/old.md"), &mut |step| {
            if step == Step::Planned {
                std::fs::remove_dir(root.0.join("swap")).unwrap();
                std::os::unix::fs::symlink(outside.path(), root.0.join("swap")).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath, "TOCTOU escape: {err:?}");
        assert!(root.0.join("a/old.md").exists());
        assert!(!outside.path().join("old.md").exists());
        assert_eq!(read(&root, "b/ref.md"), "[[a/old]]\n");
    }

    /// PR #631 R4 P1 #1 (`relocate.rs:1362`): on a resuming retry where
    /// `new_items` is empty and OLD itself is in `disambig_items`, committing
    /// OLD allocates a new inode; a crash before `rename_new` (plus an
    /// intervening unrelated move) must not discard the active move journal.
    #[test]
    fn resuming_retry_with_old_in_disambig_items_and_empty_new_items_preserves_journal() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n[[c/old]]\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        // Run 1: b/one.md stays committed on [[c/old]] while a/old.md rolls
        // back to [[c/old]] (still needing disambiguation on run 2).
        let err1 = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        assert_eq!(read(&root, "a/old.md"), "# Old\n[[c/old]]\n");

        // Run 2: new_items is empty, a/old.md is in disambig_items. Simulate
        // SIGKILL right after a/old.md commits (new inode) and before rename.
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut journal_at_renaming = Vec::new();
        let err2 = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                journal_at_renaming = std::fs::read(&jpath).unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("a/old.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &journal_at_renaming).unwrap();

        // Intervening unrelated move runs pruning.
        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);

        // Run 3 must still keep b/one.md on [[c/old]].
        let run3 = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(run3.applied);
        assert!(
            read(&root, "b/one.md").starts_with("[[c/old]]"),
            "b/one.md retargeted after disambig OLD commit crash: {}",
            read(&root, "b/one.md")
        );
    }

    /// PR #631 R4 P1 #2 (`relocate.rs:193,:353`): an ordinary atomic edit to
    /// OLD (such as `mrd put` via temp + rename) between an interrupted move
    /// and its retry must not invalidate or prune the active move journal.
    #[test]
    fn atomic_edit_on_old_preserves_move_journal_on_retry() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Outside edit\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");

        // Ordinary atomic edit (mrd put / temp+rename) replaces a/old.md with a
        // fresh inode.
        fs::stage_replace_bytes(
            &root,
            FsPath::new("a/old.md"),
            b"# Old\n",
            b"# Old edited\n",
        )
        .unwrap()
        .commit()
        .unwrap();

        // Intervening unrelated move runs pruning.
        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "c/old.md"), "# Old edited\n");
    }

    /// PR #631 R4 P2 #1 (`relocate.rs:210`): if a crash leaves a mixed file
    /// uncommitted in the journal AND an outside writer edits that file before
    /// retry (changing its digest away from `pre_image` while leaving its
    /// unrewritten `[[a/old]]` and legitimate `[[c/old]]`), retry must still
    /// disambiguate its legitimate `[[c/old]]` to `[[x/c/old]]`.
    #[test]
    fn outside_edit_to_uncommitted_mixed_file_still_disambiguates_on_retry() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/mixed.md", "[[a/old]] and [[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath).unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &pre_commit_journal).unwrap();

        // Outside writer appends a note to the uncommitted mixed file.
        write(
            &root,
            "b/mixed.md",
            "[[a/old]] and [[c/old]]\n\n# Outside note\n",
        );

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert!(read(&root, "b/one.md").starts_with("[[c/old]]"));
        assert_eq!(
            read(&root, "b/mixed.md"),
            "[[c/old]] and [[x/c/old]]\n\n# Outside note\n",
            "outside-edited uncommitted mixed file must still disambiguate [[c/old]]"
        );
    }

    /// PR #631 R5 P1 #1a (`relocate.rs:398`): `taken_while_landing` persists
    /// an active recovery journal while an intruder occupies NEW; an unrelated
    /// move running `prune_stale_move_journals` before the user clears NEW
    /// must NOT prune that active journal while OLD is still alive.
    #[test]
    fn taken_while_landing_preserves_journal_across_unrelated_move() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(jpath.exists(), "taken_while_landing must keep journal");

        // While intruder c/old.md STILL occupies NEW, an unrelated move lands
        // and runs prune_stale_move_journals.
        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);
        assert!(
            jpath.exists(),
            "unrelated move must not prune active taken_while_landing journal while OLD is alive"
        );

        // User clears intruder and retries a/old.md -> c/old.md.
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert!(
            read(&root, "b/one.md").starts_with("[[c/old]]"),
            "b/one.md must stay on [[c/old]], got: {}",
            read(&root, "b/one.md")
        );
    }

    /// PR #631 R5 P1 #1b (`relocate.rs:398`): a stranded two-step case-only
    /// rename journal (`stranded_tmp` still alive on disk) must survive an
    /// unrelated move's pruning even when an intruder occupies NEW.
    #[test]
    fn stranded_case_rename_journal_survives_unrelated_move_with_intruder_at_new() {
        let (_tmp, root) = corpus(&[
            ("a/Old.md", "# Old\n"),
            ("b/one.md", "[[a/Old]]\n"),
            ("d/other.md", "# Unrelated\n"),
            ("e/ref.md", "[[d/other]]\n"),
        ]);
        // Simulate step 1 moving a/Old.md -> stranded_tmp and an intruder
        // creating a/old.md (distinct entry at NEW).
        let stranded_rel = "a/.mrd-move-case.1.2.tmp";
        std::fs::rename(root.0.join("a/Old.md"), root.0.join(stranded_rel)).unwrap();
        write(&root, "a/old.md", "# Intruder\n");

        let mut entries = BTreeMap::new();
        entries.insert(
            "b/one.md".to_owned(),
            JournalEntry {
                pre: leaf_digest_hex(b"[[a/Old]]\n"),
                post: leaf_digest_hex(b"[[a/old]]\n"),
                minted: BTreeMap::from([("a/old".to_owned(), "a/old.md".to_owned())]),
                legacy_full_path: false,
                retired: BTreeSet::new(),
                pending: None,
            },
        );
        write_move_journal(&root, "a/Old.md", "a/old.md", &entries, Some(stranded_rel)).unwrap();
        let jpath = root.0.join(move_journal_rel("a/Old.md", "a/old.md"));
        assert!(jpath.exists());

        let other = relocate(&root, &args("d/other.md", "f/other.md")).unwrap();
        assert!(other.applied);
        assert!(
            jpath.exists(),
            "unrelated move must not prune stranded case-rename journal while stranded_tmp is alive"
        );
    }

    /// PR #631 R5 P1 #2 (`query/src/relocate.rs:392`): an outside edit to an
    /// already-committed file that carries intentionally kept `Decision::Keep`
    /// links (frontmatter alias, bare name, or unique suffix) must NOT drop it
    /// from `resuming_paths` or silently retarget its `[[NEW]]` link on retry.
    #[test]
    fn outside_edit_to_committed_file_with_kept_links_preserves_resuming() {
        // Subcase 1: single-file move with frontmatter alias + bare name winner.
        let (_tmp, root) = corpus(&[
            ("a/old.md", "---\naliases: [old-alias]\n---\n# Old\n"),
            ("b/one.md", "[[a/old]] and [[old-alias]] and [[old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[c/old]] and [[old-alias]] and [[old]]\n"
        );

        // Outside edit appends a note to the committed file.
        write(
            &root,
            "b/one.md",
            "[[c/old]] and [[old-alias]] and [[old]]\n\n# Note\n",
        );

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[c/old]] and [[old-alias]] and [[old]]\n\n# Note\n",
            "kept alias/bare links must not disqualify committed edited file"
        );

        // Subcase 2: directory move with kept bare name + unique suffix.
        let (_tmp2, root2) = corpus(&[
            ("a/p1.md", "# P1\n"),
            ("a/sub/unique.md", "# Unique\n"),
            ("b/one.md", "[[a/p1]] and [[unique]] and [[sub/unique]]\n"),
            ("b/two.md", "[[a/p1]]\n"),
            ("x/c/p1.md", "# Other\n"),
        ]);
        let err2 = relocate_inner(&root2, &args("a", "c"), &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/two.md", "[[a/p1]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        assert_eq!(
            read(&root2, "b/one.md"),
            "[[c/p1]] and [[unique]] and [[sub/unique]]\n"
        );

        write(
            &root2,
            "b/one.md",
            "[[c/p1]] and [[unique]] and [[sub/unique]]\n\n# Note\n",
        );

        let retry2 = relocate(&root2, &args("a", "c")).unwrap();
        assert!(retry2.applied);
        assert_eq!(
            read(&root2, "b/one.md"),
            "[[c/p1]] and [[unique]] and [[sub/unique]]\n\n# Note\n",
            "kept bare/suffix links in dir move must not disqualify committed edited file"
        );
    }

    /// PR #631 R5 P2 #1 (`relocate.rs:94,:1322`): a second outside edit to an
    /// already-`edited` journaled file between `Step::Planned` and `write.lock`
    /// must fail `*raw_journal` equality and trigger a clean replan.
    #[test]
    fn second_outside_edit_to_edited_journaled_file_between_plan_and_lock_replans() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/mixed.md", "[[a/old]] and [[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath).unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &pre_commit_journal).unwrap();

        // Edit #1: distinct from pre & post, with NO [[a/old]], so off-lock
        // planning places b/mixed.md in `edited` and admits it to resuming_paths.
        write(&root, "b/mixed.md", "[[c/old]]\n# edit 1\n");

        // Edit #2 at Step::Planned (before write.lock): restores [[a/old]] and
        // legitimate [[c/old]] with another digest still != pre && != post.
        let mut edited_once = false;
        let retry = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Planned && !edited_once {
                edited_once = true;
                write(&root, "b/mixed.md", "[[a/old]] and [[c/old]]\n# edit 2\n");
            }
        })
        .unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/mixed.md"),
            "[[c/old]] and [[x/c/old]]\n# edit 2\n",
            "second edit between planning and write.lock must replan and disambiguate [[c/old]]"
        );
    }

    /// PR #631 R5 P2 #2 (`relocate.rs:437` + `query/src/relocate.rs`): a
    /// `.canvas` whose only NEW rewrite is a `file` node (not an ambient text
    /// wikilink) must NOT enter `new_items` / the journal; even after an
    /// interrupted run + outside edit to the canvas, retry must still
    /// disambiguate its text-node `[[c/old]]` to `[[x/c/old]]`.
    #[test]
    fn canvas_with_only_file_node_to_old_not_journaled_and_preserves_disambig() {
        let board_v1 = r#"{"nodes":[{"id":"1","type":"file","file":"a/old.md","x":0,"y":0,"width":100,"height":100},{"id":"2","type":"text","text":"[[c/old]]","x":200,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let board_v2 = r#"{"nodes":[{"id":"1","type":"file","file":"a/old.md","x":10,"y":0,"width":100,"height":100},{"id":"2","type":"text","text":"[[c/old]]","x":200,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("board.canvas", board_v1),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath).unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &pre_commit_journal).unwrap();

        let jval: serde_json::Value = serde_json::from_slice(&pre_commit_journal).unwrap();
        assert!(
            jval["entries"].get("board.canvas").is_none(),
            "canvas with only file-node rewrite must not be journaled: {jval}"
        );

        // Outside edit tweaks layout coordinates of uncommitted board.canvas.
        write(&root, "board.canvas", board_v2);
        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        let after_board = read(&root, "board.canvas");
        assert!(
            after_board.contains(r#""file":"c/old.md""#),
            "file node should update to c/old.md: {after_board}"
        );
        assert!(
            after_board.contains("[[x/c/old]]"),
            "text node [[c/old]] must still disambiguate to [[x/c/old]]: {after_board}"
        );
    }

    /// PR #631 R5 P2 #3 (`relocate.rs:147` + `write.rs`): `mrd remove` and
    /// `mrd create` prune stale move journals under `write.lock` so abandoning
    /// an interrupted move without an intervening `mrd move` does not leave a
    /// stale journal to poison a subsequent fresh move.
    #[test]
    fn mrd_remove_and_mrd_create_prune_stale_move_journal() {
        // Subcase 1: mrd remove prunes the stale journal immediately.
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old 1\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(jpath.exists());

        // Clear remaining inbound link so mrd remove admits deletion.
        write(&root, "b/two.md", "# Unlinked\n");
        let old_raw = read(&root, "a/old.md");
        let old_rev = model::build(old_raw.clone(), syntax::parse(&old_raw))
            .root
            .node_rev
            .0;
        crate::write::remove(
            &root,
            None,
            &crate::write::RemoveArgs {
                id: None,
                path: Path("a/old.md".to_owned()),
                if_file_rev: Some(wire::NodeRev(old_rev)),
                actor: Some("tester".to_owned()),
                now: None,
                if_root: None,
                dry: false,
            },
            &[],
        )
        .unwrap();
        assert!(
            !jpath.exists(),
            "mrd remove must prune stale move journal immediately"
        );

        // Recreate a/old.md with NO intervening unrelated mrd move; fresh move
        // must disambiguate b/one.md's [[c/old]] to [[x/c/old]].
        write(&root, "a/old.md", "# Fresh old\n");
        let fresh = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(fresh.applied);
        assert_eq!(read(&root, "b/one.md"), "[[x/c/old]]\n");

        // Subcase 2: shell rm + mrd create prunes the stale journal before
        // creating the new a/old.md.
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old 2\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let err2 = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        let jpath2 = root2.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(jpath2.exists());

        std::fs::remove_file(root2.0.join("a/old.md")).unwrap();
        write(&root2, "b/two.md", "# Unlinked\n");
        crate::write::create(
            &root2,
            None,
            &crate::write::CreateArgs {
                id: None,
                path: Path("a/old.md".to_owned()),
                body: "# Recreated via mrd create\n".to_owned(),
                actor: Some("tester".to_owned()),
                now: None,
                if_root: None,
                dry: false,
                fields: BTreeMap::default(),
                props: BTreeMap::default(),
            },
            &[],
        )
        .unwrap();
        assert!(
            !jpath2.exists(),
            "mrd create must prune stale move journal for externally deleted OLD before birth"
        );
        let fresh2 = relocate(&root2, &args("a/old.md", "c/old.md")).unwrap();
        assert!(fresh2.applied);
        assert_eq!(read(&root2, "b/one.md"), "[[x/c/old]]\n");
    }

    /// PR #631 R5 P3 (`relocate.rs:211`): an uncommitted `edited` journal entry
    /// (rejected from `resuming_paths`) must NOT keep a zero-commit journal
    /// alive across rollbacks on a retry.
    #[test]
    fn uncommitted_edited_entry_does_not_keep_zero_commit_journal_alive() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/mixed.md", "[[a/old]] and [[c/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        // Simulate crash before any file committed, leaving b/mixed.md in journal.
        let mut entries = BTreeMap::new();
        entries.insert(
            "b/mixed.md".to_owned(),
            JournalEntry {
                pre: leaf_digest_hex(b"[[a/old]] and [[c/old]]\n"),
                post: leaf_digest_hex(b"[[c/old]] and [[x/c/old]]\n"),
                minted: BTreeMap::from([("c/old".to_owned(), "c/old.md".to_owned())]),
                legacy_full_path: false,
                retired: BTreeSet::new(),
                pending: None,
            },
        );
        write_move_journal(&root, "a/old.md", "c/old.md", &entries, None).unwrap();
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(jpath.exists());

        // Outside edit changes b/mixed.md while keeping [[a/old]], so it lands
        // in raw_journal.edited but is NOT admitted into resuming_paths.
        write(&root, "b/mixed.md", "[[a/old]] and [[c/old]]\n# note\n");

        // Run 2 hits taken_while_landing and rolls back b/mixed.md completely
        // (kept == 0). Zero files ever committed, so journal must be cleared.
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        assert!(
            !jpath.exists(),
            "zero-commit rollback must clear journal instead of keeping unadmitted edited entry"
        );
    }

    /// PR #631 R6 P1 #1 (`query/src/relocate.rs:426`): in a directory move
    /// `a -> b` containing both `a/c.md` and nested twin `a/b/c.md`, an
    /// already-committed, outside-edited file carrying `[[b/c]]` must stay on
    /// `[[b/c]]` (recognized as already minted) while an uncommitted file
    /// carrying `[[b/c]]` targeting `a/b/c.md` is still rewritten to `[[b/b/c]]`.
    #[test]
    fn dir_move_nested_twin_edited_committed_file_preserves_minted_link() {
        let (_tmp, root) = corpus(&[
            ("a/c.md", "# C\n"),
            ("a/b/c.md", "# Nested C\n"),
            ("z/one.md", "[[a/c]]\n"),
            ("z/two.md", "[[a/c]]\n"),
            ("z/uncommitted.md", "[[b/c]]\n"),
        ]);
        let err = relocate_inner(&root, &args("a", "b"), &mut |step| {
            if step == Step::Landing {
                write(&root, "z/two.md", "[[a/c]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "z/one.md"), "[[b/c]]\n");

        // Outside edit to already-committed z/one.md moves it to `edited`.
        write(&root, "z/one.md", "[[b/c]]\n\n# Note\n");

        let retry = relocate(&root, &args("a", "b")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "z/one.md"),
            "[[b/c]]\n\n# Note\n",
            "already-minted [[b/c]] in edited committed file must not be retargeted to [[b/b/c]]"
        );
        assert_eq!(
            read(&root, "z/uncommitted.md"),
            "[[b/b/c]]\n",
            "uncommitted [[b/c]] targeting a/b/c.md must still rewrite to [[b/b/c]]"
        );
    }

    /// PR #631 R6 P1 #2 (`relocate.rs:442`, `query/src/relocate.rs:861-895`):
    /// shortest-unique-suffix and bare-name rewrites targeting moved pages must
    /// be journaled with their minted `(key -> dest)` pairs and preserved on
    /// crash-retry even with zero outside edits.
    #[test]
    fn suffix_and_bare_rewrites_preserved_on_interrupted_retry() {
        // (a) Directory move minting shortest unique suffix [[b/foo]].
        let (_t1, r1) = corpus(&[
            ("a/b/foo.md", "# Foo\n"),
            ("a/b/b/foo.md", "# Nested Foo\n"),
            ("ref1.md", "[[b/b/foo]]\n"),
            ("ref2.md", "[[b/b/foo]]\n"),
        ]);
        let e1 = relocate_inner(&r1, &args("a/b", "c/a"), &mut |step| {
            if step == Step::Landing {
                write(&r1, "ref2.md", "[[b/b/foo]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(e1.code, ErrorCode::IoError);
        assert_eq!(read(&r1, "ref1.md"), "[[b/foo]]\n");
        let retry1 = relocate(&r1, &args("a/b", "c/a")).unwrap();
        assert!(retry1.applied);
        assert_eq!(
            read(&r1, "ref1.md"),
            "[[b/foo]]\n",
            "suffix rewrite [[b/foo]] must be preserved on retry, not retargeted to [[a/foo]]"
        );

        // (b) Shortest unique suffix [[c/old]] shadowing an unmoved page's alias.
        let (_t2, r2) = corpus(&[
            ("a/sub/old.md", "# Old\n"),
            (
                "z/unrelated.md",
                "---\naliases: [c/old]\n---\n# Unrelated\n",
            ),
            ("b/one.md", "[[sub/old]]\n"),
            ("b/two.md", "[[sub/old]]\n"),
        ]);
        let e2 = relocate_inner(&r2, &args("a/sub/old.md", "p/c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&r2, "b/two.md", "[[sub/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(e2.code, ErrorCode::IoError);
        assert_eq!(read(&r2, "b/one.md"), "[[c/old]]\n");
        let retry2 = relocate(&r2, &args("a/sub/old.md", "p/c/old.md")).unwrap();
        assert!(retry2.applied);
        assert_eq!(
            read(&r2, "b/one.md"),
            "[[c/old]]\n",
            "suffix [[c/old]] shadowing alias must be preserved on retry"
        );

        // (c) Bare rename [[old]] -> [[new]] shadowing an unmoved page's alias.
        let (_t3, r3) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("z/unrelated.md", "---\naliases: [new]\n---\n# Unrelated\n"),
            ("b/one.md", "[[old]]\n"),
            ("b/two.md", "[[old]]\n"),
        ]);
        let e3 = relocate_inner(&r3, &args("a/old.md", "c/new.md"), &mut |step| {
            if step == Step::Landing {
                write(&r3, "b/two.md", "[[old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(e3.code, ErrorCode::IoError);
        assert_eq!(read(&r3, "b/one.md"), "[[new]]\n");
        let retry3 = relocate(&r3, &args("a/old.md", "c/new.md")).unwrap();
        assert!(
            retry3.applied,
            "bare rename [[new]] shadowing alias must converge on retry, not refuse ambiguous_ref: {:?}",
            retry3.plan.ambiguous
        );
        assert_eq!(read(&r3, "b/one.md"), "[[new]]\n");
    }

    /// PR #631 R6 P2 #1 (`query/src/relocate.rs:452`): an outside-edited
    /// uncommitted `.canvas` that dropped `[[a/old]]` from its text node while
    /// still carrying `file: "a/old.md"` in `slots.files` must NOT be admitted
    /// into `resuming_minted`, so retry still disambiguates `[[c/old]]`.
    #[test]
    fn canvas_unrewritten_file_node_disqualifies_edited_uncommitted_canvas() {
        let board_v1 = r#"{"nodes":[{"id":"1","type":"file","file":"a/old.md","x":0,"y":0,"width":100,"height":100},{"id":"2","type":"text","text":"[[a/old]] and [[c/old]]","x":200,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let board_v2 = r#"{"nodes":[{"id":"1","type":"file","file":"a/old.md","x":0,"y":0,"width":100,"height":100},{"id":"2","type":"text","text":"[[c/old]]","x":200,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
            ("board.canvas", board_v1),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        let mut pre_commit_journal = Vec::new();
        let err = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renaming {
                pre_commit_journal = std::fs::read(&jpath).unwrap();
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join("b/one.md"))
                    .unwrap()
                    .write_all(b"\n")
                    .unwrap();
                write(&root, "c/old.md", "# Intruder\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadPath);
        std::fs::remove_file(root.0.join("c/old.md")).unwrap();
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        std::fs::write(&jpath, &pre_commit_journal).unwrap();

        // Outside edit removes [[a/old]] from text node while file:"a/old.md"
        // stays unrewritten (proving the canvas never landed).
        write(&root, "board.canvas", board_v2);
        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        let after_board = read(&root, "board.canvas");
        assert!(
            after_board.contains("[[x/c/old]]"),
            "canvas with unrewritten file node must still disambiguate [[c/old]]: {after_board}"
        );
    }

    /// PR #631 R6 P2 #2 + P3 #1: replication birth (`if_absent`) prunes stale
    /// move journals before creating an externally deleted OLD, and `ENOTDIR`
    /// (ancestor directory replaced by a regular file) counts as absent in
    /// `prune_stale_move_journals`.
    #[test]
    fn replicate_birth_and_enotdir_prune_stale_move_journals() {
        // Subcase 1: write::replicate birth prunes stale journal.
        let (_t1, r1) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let e1 = relocate_inner(&r1, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&r1, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(e1.code, ErrorCode::IoError);
        let j1 = r1.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(j1.exists());

        std::fs::remove_file(r1.0.join("a/old.md")).unwrap();
        let body = "# Replicated old\n".to_owned();
        let rev = model::build(body.clone(), syntax::parse(&body))
            .root
            .node_rev
            .0;
        crate::write::replicate(
            &r1,
            None,
            &crate::write::ReplicateArgs {
                path: Path("a/old.md".to_owned()),
                body,
                rev: wire::NodeRev(rev),
                if_file_rev: None,
                if_absent: true,
                actor: Some("peer".to_owned()),
                now: None,
            },
            None,
            None,
        )
        .unwrap();
        assert!(
            !j1.exists(),
            "write::replicate birth must prune stale move journal before landing"
        );

        // Subcase 2: ENOTDIR when ancestor directory `a` is replaced by a file.
        let (_t2, r2) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[a/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let e2 = relocate_inner(&r2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&r2, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(e2.code, ErrorCode::IoError);
        let j2 = r2.0.join(move_journal_rel("a/old.md", "c/old.md"));
        assert!(j2.exists());

        std::fs::remove_dir_all(r2.0.join("a")).unwrap();
        std::fs::write(r2.0.join("a"), "regular file replacing dir\n").unwrap();
        prune_stale_move_journals(&r2);
        assert!(
            !j2.exists(),
            "prune_stale_move_journals must treat ENOTDIR on OLD as absent"
        );
    }

    /// Rolling-upgrade compatibility: a pre-upgrade journal entry on disk
    /// without a `"minted"` field still loads and protects full-path `[[NEW]]`
    /// links on retry.
    #[test]
    fn legacy_move_journal_without_minted_field_remains_compatible() {
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[c/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
            ("x/c/old.md", "# Other\n"),
        ]);
        let jpath = root.0.join(move_journal_rel("a/old.md", "c/old.md"));
        std::fs::create_dir_all(jpath.parent().unwrap()).unwrap();
        let legacy = serde_json::json!({
            "old": "a/old.md",
            "new": "c/old.md",
            "entries": {
                "b/one.md": {
                    "pre": leaf_digest_hex(b"[[a/old]]\n"),
                    "post": leaf_digest_hex(b"[[c/old]]\n"),
                }
            }
        });
        std::fs::write(&jpath, legacy.to_string()).unwrap();

        let retry = relocate(&root, &args("a/old.md", "c/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root, "b/one.md"), "[[c/old]]\n");
        assert_eq!(read(&root, "b/two.md"), "[[c/old]]\n");
    }

    /// PR #662 R1 P1 #2 (`relocate.rs:1839`): `ReadBack::take` reads rewritten
    /// `.canvas` files under `.meridian/write.lock` via `fs::read_member_nofollow`,
    /// never following a symlink outside the root or blocking on a FIFO.
    #[cfg(unix)]
    #[test]
    fn read_back_rewritten_canvas_does_not_follow_symlink_or_block_on_fifo() {
        let outside = tempfile::tempdir().unwrap();
        let outside_canvas = outside.path().join("escape.canvas");
        std::fs::write(
            &outside_canvas,
            r#"{"nodes":[{"id":"1","type":"text","text":"[[missing-escape]]"}],"edges":[]}"#,
        )
        .unwrap();

        let board = r#"{"nodes":[{"id":"1","type":"file","file":"a/old.md","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("board.canvas", board)]);
        let out = relocate_inner(&root, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renamed {
                let p = root.0.join("board.canvas");
                std::fs::remove_file(&p).unwrap();
                std::os::unix::fs::symlink(&outside_canvas, &p).unwrap();
            }
        })
        .unwrap();
        assert!(out.applied);
        assert_eq!(
            out.read_back.unwrap().dangling,
            0,
            "ReadBack::take must not follow symlinked rewritten canvas to outside target"
        );

        let (_tmp2, root2) = corpus(&[("a/old.md", "# Old\n"), ("board.canvas", board)]);
        let out2 = relocate_inner(&root2, &args("a/old.md", "c/old.md"), &mut |step| {
            if step == Step::Renamed {
                let p = root2.0.join("board.canvas");
                std::fs::remove_file(&p).unwrap();
                let cpath = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
                let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
                assert_eq!(rc, 0, "mkfifo failed");
            }
        })
        .unwrap();
        assert!(out2.applied);
    }

    /// PR #665 R1 P1 #1 (`query/src/relocate.rs:919`): when a competing twin is
    /// created between an interrupted move and retry so a minted link no longer
    /// resolves cleanly to its recorded destination under `after`, retry must
    /// never fall through to `index.resolve_linkpath` and silently hijack onto
    /// the intruder — path-bearing suffixes upgrade and bare links refuse.
    #[test]
    fn competing_twin_on_retry_upgrades_suffix_and_refuses_bare_instead_of_hijacking() {
        // Case A (suffix): a/p/old.md -> d/x/old.md mints [[x/old]] in b/one.md;
        // crash before rename; intruder creates x/old.md; retry upgrades b/one.md
        // to [[d/x/old]].
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        write(&root, "x/old.md", "# Intruder\n");
        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n",
            "retry must upgrade hijacked minted suffix [[x/old]] -> [[d/x/old]]"
        );

        // Case B (bare): a/old.md -> c/target.md mints [[target]] in b/one.md
        // (b/two.md uses full path [[a/old]] so b/two.md does not mask b/one.md);
        // crash before rename; intruder creates b/target.md; retry must refuse
        // Ambiguous on b/one.md.
        let (_tmp2, root2) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/one.md", "[[old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
        ]);
        let err2 = relocate_inner(&root2, &args("a/old.md", "c/target.md"), &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/two.md", "[[a/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        assert_eq!(read(&root2, "b/one.md"), "[[target]]\n");

        write(&root2, "b/target.md", "# Intruder\n");
        let retry2 = relocate(&root2, &args("a/old.md", "c/target.md")).unwrap();
        assert!(
            !retry2.applied
                && retry2
                    .plan
                    .ambiguous
                    .iter()
                    .any(|a| a.source == "b/one.md" && a.linkpath == "target"),
            "bare minted [[target]] stolen by intruder b/target.md must refuse Ambiguous on b/one.md, got: {retry2:?}"
        );
    }

    /// PR #665 R1 P1 #2 (`write.rs`/`replicate.rs`): when an abandoned directory
    /// move's OLD was externally deleted (`rm -rf dir`) and a birth creates
    /// `dir/new.md` via `replicate_batch` or `create`, stale move journals must
    /// be pruned under `write.lock` BEFORE `create_dir_all("dir")` recreates OLD.
    #[test]
    fn birth_recreating_deleted_old_dir_prunes_stale_journal_before_mkdir() {
        let (_tmp, root) = corpus(&[
            ("dir/old.md", "# Old\n"),
            ("b/one.md", "[[dir/old]]\n"),
            ("b/two.md", "[[dir/old]]\n"),
            ("x/dest/old.md", "# Twin\n"),
        ]);
        let err = relocate_inner(&root, &args("dir", "dest"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[dir/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        let jpath = root.0.join(move_journal_rel("dir", "dest"));
        assert!(jpath.exists());

        std::fs::remove_dir_all(root.0.join("dir")).unwrap();
        assert!(!root.0.join("dir").exists());

        let body = "# New\n".to_owned();
        let rev = model::build(body.clone(), syntax::parse(&body))
            .root
            .node_rev
            .0;
        crate::write::replicate_batch(
            &root,
            None,
            &crate::write::ReplicateBatchArgs {
                files: vec![crate::write::ReplicateFileArgs {
                    path: Path("dir/new.md".to_owned()),
                    body,
                    rev: wire::NodeRev(rev),
                    if_file_rev: None,
                    if_absent: true,
                }],
                actor: Some("tester".to_owned()),
                now: None,
            },
            None,
            None,
        )
        .unwrap();
        assert!(
            !jpath.exists(),
            "replicate_batch birth recreating deleted OLD dir must prune stale move journal before create_dir_all"
        );
    }

    /// PR #665 R1 P2 (`query/src/relocate.rs:475`): `resolve_edited_resuming`
    /// must reject outside-edited files that still carry an unrewritten rooted
    /// wikilink, `frontmatter_rooted` string, or `meridian-lock` row to OLD.
    #[test]
    fn resolve_edited_resuming_rejects_unrewritten_rooted_and_lock_refs() {
        let mut lk = lock::Lock::new();
        lk.upsert_pin(lock::PinEntry::new(
            "a/old",
            "9ae3f1deadbeef",
            lock::Selector::Path(vec!["Old".to_owned()]),
            "fp1.span2.b3.a8222f5a",
        ));
        let locked_body = format!("# Locked\n\n{}\n", lock::render(&lk));
        let (_tmp, root) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/rooted.md", "[[wiki:a/old]]\n"),
            ("b/fm.md", "---\nref: wiki:a/old.md\n---\n# FM\n"),
            ("b/locked.md", locked_body.as_str()),
        ]);
        let mut world = World::new();
        let (fold, moves) = world.moves(&root).unwrap();
        world.absorb(&root, &fold, &moves).unwrap();
        let canvases = world.canvases(&root).unwrap();
        let spec = MoveSpec {
            old: "a/old.md".to_owned(),
            new: "c/old.md".to_owned(),
            is_dir: false,
            immutable: Vec::new(),
            root_names: vec!["wiki".to_owned()],
            resuming_minted: BTreeMap::new(),
        };
        let mut edited: BTreeMap<String, planner::ResumingMinted> = BTreeMap::new();
        for p in ["b/rooted.md", "b/fm.md", "b/locked.md"] {
            edited.insert(p.to_owned(), planner::ResumingMinted::default());
        }
        let admitted = planner::resolve_edited_resuming(
            &world.at.index,
            &world.at.docs,
            &canvases,
            &spec,
            &edited,
        );
        assert!(
            admitted.is_empty(),
            "files with unrewritten rooted wikilink, frontmatter_rooted, or meridian-lock must not be admitted: {admitted:?}"
        );
    }

    /// PR #665 R2 P1 #1 + P2 #1 (`relocate.rs:95-105`): `merge_journal_entry`
    /// preserves `legacy_full_path` orthogonally when merging incoming `minted`
    /// onto a legacy entry, and prunes `retired` suffix keys after an upgrade.
    #[test]
    fn merge_journal_entry_preserves_legacy_fallback_and_prunes_retired_keys() {
        let mut existing = JournalEntry {
            pre: "pre".to_owned(),
            post: "post1".to_owned(),
            minted: BTreeMap::from([("x/old".to_owned(), "d/x/old.md".to_owned())]),
            legacy_full_path: true,
            retired: BTreeSet::new(),
            pending: None,
        };
        let incoming = JournalEntry {
            pre: "pre".to_owned(),
            post: "post2".to_owned(),
            minted: BTreeMap::from([("d/x/old".to_owned(), "d/x/old.md".to_owned())]),
            legacy_full_path: false,
            retired: BTreeSet::from(["x/old".to_owned()]),
            pending: None,
        };
        let mut planned = existing.clone();
        stage_pending_journal_entry(&mut planned, &incoming);
        assert_eq!(planned.post, "post1");
        assert!(
            planned.minted.contains_key("x/old") && !planned.minted.contains_key("d/x/old"),
            "pre-commit stage must leave committed (post, minted) untouched"
        );
        let pending = planned.pending.as_ref().expect("pending staged");
        assert_eq!(pending.post, "post2");
        assert!(pending.minted.contains_key("d/x/old"));
        assert!(pending.retired.contains("x/old"));
        assert!(
            planned.legacy_full_path,
            "staging pending transition must never drop legacy_full_path fallback"
        );
        merge_committed_journal_entry(&mut existing, &incoming);
        assert_eq!(existing.post, "post2");
        assert!(
            existing.pending.is_none(),
            "committed merge must clear pending transition"
        );
        assert!(
            existing.legacy_full_path,
            "merging new minted keys must never drop legacy_full_path fallback"
        );
        assert!(
            !existing.minted.contains_key("x/old"),
            "retired suffix key must be pruned on committed upgrade"
        );
        assert_eq!(
            existing.minted.get("d/x/old").map(String::as_str),
            Some("d/x/old.md")
        );
    }

    /// PR #665 R2 P1 #3 (`query/src/relocate.rs:489`): an outside-edited
    /// committed file (`journal.edited`) whose minted suffix link is later
    /// shadowed by a competing twin must still be admitted into
    /// `resuming_minted` so `decide_resuming_minted` upgrades it instead of
    /// hijacking it onto the twin.
    #[test]
    fn outside_edited_committed_file_with_competing_twin_upgrades_minted_suffix() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        // Outside edit puts b/one.md into `journal.edited`, AND intruder creates
        // competing twin `x/old.md` before retry.
        write(&root, "b/one.md", "[[x/old]]\n# note\n");
        write(&root, "x/old.md", "# Intruder\n");

        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n# note\n",
            "outside-edited committed file must upgrade [[x/old]] -> [[d/x/old]], not hijack onto x/old.md"
        );
    }

    /// PR #665 R2 P1 #4 (`relocate.rs:1635`): an unrelated move whose NEW
    /// parent recreates an externally deleted OLD directory must prune the
    /// stale move journal under `write.lock` BEFORE `create_dir_all_tracked`.
    #[test]
    fn unrelated_move_recreating_deleted_old_dir_prunes_stale_journal_before_mkdir() {
        let (_tmp, root) = corpus(&[
            ("dir/old.md", "# Old\n"),
            ("b/one.md", "[[dir/old]]\n"),
            ("b/two.md", "[[dir/old]]\n"),
            ("x/dest/old.md", "# Twin\n"),
            ("other/src.md", "# Other\n"),
        ]);
        let err = relocate_inner(&root, &args("dir", "dest"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[dir/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        let jpath = root.0.join(move_journal_rel("dir", "dest"));
        assert!(jpath.exists());

        std::fs::remove_dir_all(root.0.join("dir")).unwrap();
        let unrelated = relocate(&root, &args("other/src.md", "dir/src.md")).unwrap();
        assert!(unrelated.applied);
        assert!(
            !jpath.exists(),
            "unrelated move recreating deleted OLD dir must prune stale journal before create_dir_all_tracked"
        );
    }

    /// PR #662 R2 P1 (`relocate.rs:1822-1838`): `ReadBack::take` must key moved
    /// `.canvas` files by `ops.landed_at(root)` (not lexical `ops.new`) and
    /// filter by `.canvas` extension and domain membership so a moved rewritten
    /// canvas behind an in-root symlinked parent is read back cleanly (never
    /// dropped by `O_NOFOLLOW`) and canvases crossing domain/carrier boundaries
    /// are omitted or discovered accurately.
    #[cfg(unix)]
    #[test]
    fn read_back_moved_canvas_uses_landed_at_and_domain_filter() {
        let board = r#"{"nodes":[{"id":"1","type":"file","file":"src/target.md","x":0,"y":0,"width":100,"height":100},{"id":"2","type":"text","text":"[[missing-dangling]]","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let (_tmp, root) = corpus(&[
            ("src/target.md", "# Target\n"),
            ("src/board.canvas", board),
            ("real/keep.md", "# Keep\n"),
        ]);
        std::os::unix::fs::symlink(root.0.join("real"), root.0.join("link")).unwrap();

        let out = relocate(&root, &args("src", "link/src")).unwrap();
        assert!(out.applied);
        assert_eq!(
            out.read_back.unwrap().dangling,
            2,
            "moved rewritten canvas behind in-root symlinked parent must be read at landed_at \
             (1 dangling rewritten file link behind symlink + 1 [[missing-dangling]])"
        );

        // Moving a `.canvas` out of carrier scope (non-`.canvas` extension) drops
        // its links from the read-back census.
        let (_tmp2, root2) = corpus(&[("board.canvas", board), ("src/target.md", "# Target\n")]);
        let out2 = relocate(&root2, &args("board.canvas", "board.txt")).unwrap();
        assert!(out2.applied);
        assert_eq!(
            out2.read_back.unwrap().dangling,
            0,
            "canvas renamed to non-.canvas leaves carrier scope"
        );

        // Moving a `.canvas` out of an excluded dot-dir into the domain enters
        // carrier scope and reports its dangling link in read_back.
        let (_tmp3, root3) = corpus(&[
            (".drafts/board.canvas", board),
            ("src/target.md", "# Target\n"),
        ]);
        let out3 = relocate(&root3, &args(".drafts/board.canvas", "board.canvas")).unwrap();
        assert!(out3.applied);
        assert_eq!(
            out3.read_back.unwrap().dangling,
            1,
            "canvas moved from dot-dir into domain enters carrier scope"
        );
    }

    /// PR #662 R2 P2 (`relocate.rs:540,:1266`): `.meridian/staging` must be a
    /// real directory (never followed through a symlink for sweeping or staging).
    #[cfg(unix)]
    #[test]
    fn staging_dir_symlink_is_refused_and_never_swept() {
        let outside = tempfile::tempdir().unwrap();
        // Matches `staged_temp_pid` (`'.<base>.<dead_pid>.<nanos>.<seq>.tmp'`)
        // so `sweep_dead_staged_temps` would delete it if the symlink were followed.
        let sentinel = outside.path().join(".stale.99999999.1.0.tmp");
        std::fs::write(&sentinel, "keep-me\n").unwrap();

        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root.0.join(".meridian")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.0.join(STAGING_DIR)).unwrap();

        let err = relocate(&root, &args("a/old.md", "c/old.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert!(
            sentinel.exists(),
            "symlinked .meridian/staging must never be swept"
        );
        assert!(root.0.join("a/old.md").exists(), "nothing was moved");

        // Confirm the same sentinel IS swept when pointed at a real directory.
        fs::sweep_dead_staged_temps(outside.path());
        assert!(
            !sentinel.exists(),
            "sentinel must be genuinely sweepable on a real directory"
        );
    }

    /// PR #668 R1 P1 (`relocate.rs:252`): concurrent `ensure_staging_dir` calls
    /// off `write.lock` must tolerate `AlreadyExists` without aborting.
    #[test]
    fn ensure_staging_dir_tolerates_concurrent_creation() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n")]);
        let staging = root.0.join(STAGING_DIR);
        let root_ref = &root;
        let staging_ref = &staging;
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(move || ensure_staging_dir(root_ref, staging_ref)))
                .collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
        });
        assert!(staging.is_dir());
    }

    /// PR #662 R2 P2 (`relocate.rs:2235`): `check_renames_in_domain` must check
    /// the canonical destination as well as lexical `new_path`, refusing moves
    /// through an in-root symlink into `.archive/` or a custom-ignored dir.
    #[cfg(unix)]
    #[test]
    fn move_through_symlink_into_excluded_dir_is_refused() {
        let (_tmp, root) = corpus(&[("a/old.md", "# Old\n"), ("b/ref.md", "[[a/old]]\n")]);
        std::fs::create_dir_all(root.0.join(".archive")).unwrap();
        std::os::unix::fs::symlink(root.0.join(".archive"), root.0.join("link-dot")).unwrap();

        let err = relocate(&root, &args("a/old.md", "link-dot/old.md")).unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::BadPath,
            "move through symlink into .archive/ must be refused as out-of-domain"
        );
        assert!(root.0.join("a/old.md").exists());

        write(
            &root,
            "meridian/domain.md",
            "---\nignore:\n  - secret/**\n---\n",
        );
        std::fs::create_dir_all(root.0.join("secret")).unwrap();
        std::os::unix::fs::symlink(root.0.join("secret"), root.0.join("link-ignored")).unwrap();

        let err2 = relocate(&root, &args("a/old.md", "link-ignored/old.md")).unwrap_err();
        assert_eq!(
            err2.code,
            ErrorCode::BadPath,
            "move through symlink into custom-ignored dir must be refused as out-of-domain"
        );
        assert!(root.0.join("a/old.md").exists());
    }

    /// PR #665 R3 P1 #1 (`relocate.rs:1711-1725`): pre-commit `planned_entries`
    /// must NOT prune `incoming.retired` minted keys before `commit_unsynced`
    /// runs. If the process crashes after writing the pre-commit journal and
    /// before committing the upgrade, the prior minted key must remain in the
    /// journal so Run 3 still recognizes and upgrades it instead of leaving it
    /// on the intruder.
    #[test]
    fn pre_commit_planned_entries_keeps_retired_key_across_crash_before_commit() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        // Run 1: commits b/one.md (`[[p/old]]` -> `[[x/old]]`) and aborts on
        // b/two.md conflict before renaming OLD.
        let err = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        // Intruder creates `x/old.md` before Run 2.
        write(&root, "x/old.md", "# Intruder\n");

        // Run 2: plans the upgrade `[[x/old]]` -> `[[d/x/old]]` (retiring
        // `x/old`), persists `planned_entries`, and crashes BEFORE committing
        // `b/one.md`.
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
                assert!(
                    step != Step::JournalWritten,
                    "simulated crash after pre-commit journal write"
                );
            });
        }));
        assert!(crash.is_err(), "simulated crash must unwind");
        assert_eq!(
            read(&root, "b/one.md"),
            "[[x/old]]\n",
            "b/one.md was not committed before the crash"
        );

        // Verify the journal on disk still retains the un-committed `x/old`
        // minted key alongside the planned `d/x/old`.
        let jpath = root.0.join(move_journal_rel("a/p/old.md", "d/x/old.md"));
        let jval: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&jpath).unwrap()).unwrap();
        assert!(
            jval["entries"]["b/one.md"]["minted"]
                .as_object()
                .is_some_and(|m| m.contains_key("x/old")),
            "pre-commit planned_entries must retain retired key x/old until commit: {jval}"
        );

        // Run 3: must recognize `[[x/old]]` as minted and upgrade it to
        // `[[d/x/old]]` instead of keeping it on the intruder `x/old.md`.
        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n",
            "crash between pre-commit journal write and commit must not hijack [[x/old]] onto intruder"
        );
    }

    /// PR #665 R3 P1 #1 companion: once an upgraded file IS confirmed committed
    /// and a later file fails (without rolling back the upgraded file),
    /// `sync_journal_after_failure` DOES prune the retired suffix key.
    #[test]
    fn committed_upgrade_prunes_retired_key_on_partial_failure() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("b/three.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        // Run 1: commits b/one.md (`[[x/old]]`), aborts on b/two.md.
        let err1 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict1\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        // Intruder creates `x/old.md`.
        write(&root, "x/old.md", "# Intruder\n");

        // Run 2: commits b/one.md (`[[d/x/old]]`) and b/two.md (`[[d/x/old]]`),
        // then hits a write-conflict on b/three.md (`landed > 0`, no rollback).
        let err2 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/three.md", "[[p/old]]\n\n# Conflict2\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[d/x/old]]\n");

        // `sync_journal_after_failure` pruned retired `x/old` for the confirmed
        // committed `b/one.md` while keeping `d/x/old`.
        let jpath = root.0.join(move_journal_rel("a/p/old.md", "d/x/old.md"));
        let jval: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&jpath).unwrap()).unwrap();
        let minted = jval["entries"]["b/one.md"]["minted"].as_object().unwrap();
        assert!(
            !minted.contains_key("x/old"),
            "confirmed-committed upgrade must prune retired key x/old: {jval}"
        );
        assert_eq!(
            minted.get("d/x/old").and_then(serde_json::Value::as_str),
            Some("d/x/old.md")
        );

        // User legitimately adds a link to the intruder `[[x/old]]` before Run 3;
        // Run 3 must leave that new link pointing at `x/old.md` and keep
        // `[[d/x/old]]` pointing at the moved page.
        write(&root, "b/one.md", "[[d/x/old]]\n[[x/old]]\n");
        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(read(&root, "b/one.md"), "[[d/x/old]]\n[[x/old]]\n");
    }

    /// PR #665 R3 P1 #2 (`query/src/relocate.rs:482-484,:532-536`): on an
    /// upward directory move (`drafts/notes` -> `notes`), an already-rewritten
    /// rooted wikilink (`[[wiki:notes/foo]]`) must not emit a no-op rewrite
    /// that disqualifies an outside-edited resuming file or canvas in
    /// `resolve_edited_resuming` and hijacks its sibling minted link onto an
    /// unmoved twin.
    #[test]
    fn upward_move_outside_edited_file_with_rooted_link_keeps_resuming_minted() {
        let mut move_args = args("drafts/notes", "notes");
        move_args.root_names = vec!["wiki".to_owned()];

        // Sub-case A1: `.canvas` text node with rooted wikilink alongside
        // sibling ambient link.
        let board_before = r#"{"nodes":[{"id":"1","type":"text","text":"[[wiki:drafts/notes/foo]]\n[[drafts/notes/bar]]","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let second_canvas = r#"{"nodes":[{"id":"1","type":"text","text":"[[drafts/notes/bar]]","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#;
        let (_tmp_c, root_c) = corpus(&[
            ("drafts/notes/foo.md", "# Foo\n"),
            ("drafts/notes/bar.md", "# Bar\n"),
            ("x/notes/bar.md", "# Twin Bar\n"),
            ("b/a-board.canvas", board_before),
            ("b/z-board.canvas", second_canvas),
        ]);
        let err_c = relocate_inner(&root_c, &move_args, &mut |step| {
            if step == Step::Landing {
                write(
                    &root_c,
                    "b/z-board.canvas",
                    r#"{"nodes":[{"id":"1","type":"text","text":"[[drafts/notes/bar]] conflict","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#,
                );
            }
        })
        .unwrap_err();
        assert_eq!(err_c.code, ErrorCode::IoError);
        let committed_board = read(&root_c, "b/a-board.canvas");
        assert!(
            committed_board.contains("[[wiki:notes/foo]]")
                && committed_board.contains("[[notes/bar]]"),
            "{committed_board}"
        );
        let edited_board = r#"{"nodes":[{"id":"1","type":"text","text":"[[wiki:notes/foo]]\n[[notes/bar]]\n# note","x":0,"y":0,"width":100,"height":100}],"edges":[]}"#;
        write(&root_c, "b/a-board.canvas", edited_board);
        let retry_c = relocate(&root_c, &move_args).unwrap();
        assert!(retry_c.applied);
        assert_eq!(
            read(&root_c, "b/a-board.canvas"),
            edited_board,
            "already-rewritten canvas rooted wikilink must not disqualify outside-edited resuming canvas"
        );

        // Sub-case A2: markdown file with `[[drafts/notes/bar]]` committed in
        // Run 1, then outside-edited to add an already-post-move rooted
        // wikilink `[[wiki:notes/foo]]`.
        let (_tmp, root) = corpus(&[
            ("drafts/notes/foo.md", "# Foo\n"),
            ("drafts/notes/bar.md", "# Bar\n"),
            ("x/notes/bar.md", "# Twin Bar\n"),
            ("b/one.md", "[[drafts/notes/bar]]\n"),
            ("b/two.md", "[[drafts/notes/bar]]\n"),
        ]);
        let err = relocate_inner(&root, &move_args, &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[drafts/notes/bar]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[notes/bar]]\n");

        // Outside edit moves b/one.md into `journal.edited` with an
        // already-post-move rooted wikilink `[[wiki:notes/foo]]`.
        write(
            &root,
            "b/one.md",
            "[[wiki:notes/foo]]\n[[notes/bar]]\n# note\n",
        );

        let retry = relocate(&root, &move_args).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[wiki:notes/foo]]\n[[notes/bar]]\n# note\n",
            "already-rewritten rooted wikilink must not disqualify outside-edited resuming file"
        );
    }

    /// PR #665 R3 P1 #2 (`query/src/relocate.rs:532-536`): on an upward
    /// directory move (`drafts/notes` -> `notes`), an already-repointed
    /// `meridian-lock` pin (`object: "[[notes/foo]]"`) must not emit a no-op
    /// repoint that disqualifies an outside-edited resuming file in
    /// `resolve_edited_resuming` and hijacks its sibling minted link onto an
    /// unmoved twin.
    #[test]
    fn upward_move_outside_edited_file_with_meridian_lock_keeps_resuming_minted() {
        let mut move_args = args("drafts/notes", "notes");
        move_args.root_names = vec!["wiki".to_owned()];

        let mut lock = lock::Lock::new();
        lock.upsert_pin(lock::PinEntry::new(
            "drafts/notes/foo",
            "9ae3f1deadbeef",
            lock::Selector::Path(vec!["Foo".to_owned()]),
            "fp1.span2.b3.a8222f5a",
        ));
        let pinner_before = format!("[[drafts/notes/bar]]\n\n{}\n", lock::render(&lock));
        let (_tmp2, root2) = corpus(&[
            ("drafts/notes/foo.md", "# Foo\n"),
            ("drafts/notes/bar.md", "# Bar\n"),
            ("x/notes/bar.md", "# Twin Bar\n"),
            ("b/one.md", pinner_before.as_str()),
            ("b/two.md", "[[drafts/notes/bar]]\n"),
        ]);

        let err2 = relocate_inner(&root2, &move_args, &mut |step| {
            if step == Step::Landing {
                write(&root2, "b/two.md", "[[drafts/notes/bar]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        let committed_pinner = read(&root2, "b/one.md");
        assert!(
            committed_pinner.starts_with("[[notes/bar]]\n"),
            "{committed_pinner}"
        );
        assert!(
            committed_pinner.contains("object: \"[[notes/foo]]\""),
            "{committed_pinner}"
        );

        // Outside edit moves b/one.md into `journal.edited`.
        let edited_pinner = format!("{committed_pinner}# note\n");
        write(&root2, "b/one.md", &edited_pinner);

        let retry2 = relocate(&root2, &move_args).unwrap();
        assert!(retry2.applied);
        assert_eq!(
            read(&root2, "b/one.md"),
            edited_pinner,
            "already-repointed meridian-lock row must not disqualify outside-edited resuming file"
        );
    }

    /// PR #707 R1 P1 (`relocate.rs:101,:1729`): pre-commit `planned_entries`
    /// must retain prior confirmed `post` digests (`prior_posts`) across a
    /// crash at `Step::JournalWritten` so an untouched file stays classified as
    /// `journal.confirmed` even when a new file under `OLD` would otherwise
    /// disqualify it in `resolve_edited_resuming`.
    #[test]
    fn pre_commit_planned_entries_keeps_prior_post_confirmed_across_crash() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n[[p/extra]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        // Run 1: commits b/one.md (`H0 -> H1`: `[[x/old]]\n[[p/extra]]\n`) and
        // aborts on b/two.md conflict before renaming OLD.
        let err = relocate_inner(&root, &args("a/p", "d/x"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n[[p/extra]]\n");

        // Intruder creates `x/old.md` AND a new file `a/p/extra.md` lands under
        // `OLD` (making `[[p/extra]]` now resolve to a moved page).
        write(&root, "x/old.md", "# Intruder\n");
        write(&root, "a/p/extra.md", "# Extra\n");

        // Run 2: admits b/one.md via `journal.confirmed`, plans `H1 -> H2`,
        // writes pre-commit `planned_entries`, and crashes before commit.
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = relocate_inner(&root, &args("a/p", "d/x"), &mut |step| {
                assert!(
                    step != Step::JournalWritten,
                    "simulated crash after pre-commit journal write"
                );
            });
        }));
        assert!(crash.is_err(), "simulated crash must unwind");
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n[[p/extra]]\n");

        // Verify `read_move_journal` still classifies untouched b/one.md as
        // `confirmed` (discarding uncommitted `pending`) with zero stranded
        // uncommitted minted keys.
        let journal = read_move_journal(&root, "a/p", "d/x", &root.0.join("a/p")).unwrap();
        assert!(
            journal.confirmed.contains("b/one.md"),
            "untouched file must stay confirmed after pre-commit crash: {journal:?}"
        );
        assert!(
            !journal.entries["b/one.md"].minted.contains_key("d/x/old"),
            "pre-commit crash must not strand uncommitted minted keys: {journal:?}"
        );

        // Run 3: must upgrade `[[x/old]]` -> `[[d/x/old]]` AND rewrite
        // `[[p/extra]]` -> `[[x/extra]]` instead of hijacking `[[x/old]]` onto
        // intruder `x/old.md`.
        let retry = relocate(&root, &args("a/p", "d/x")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n[[x/extra]]\n",
            "pre-commit crash must not demote confirmed file and hijack [[x/old]] onto intruder"
        );
    }

    /// PR #707 R2 P1 (`relocate.rs:106-126,:281-295`): on a post-commit crash
    /// (after `H1 -> H2` commits, before `sync_journal_after_failure` / rename),
    /// `read_move_journal` must collapse `pending` into committed `(post,
    /// minted - pending.retired + pending.minted)`, clear `pending`, and prune
    /// retired keys so a subsequent legitimate link to the retired key is not
    /// hijacked.
    #[test]
    fn post_commit_crash_collapses_pending_and_prunes_retired_key() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err1 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        write(&root, "x/old.md", "# Intruder\n");

        // Run 2 commits `b/one.md` (`[[d/x/old]]`) and `b/two.md` (`[[d/x/old]]`),
        // then crashes at `Step::Renaming` BEFORE rename or journal rewrite.
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
                assert!(
                    step != Step::Renaming,
                    "simulated post-commit crash before rename"
                );
            });
        }));
        assert!(crash.is_err());
        assert_eq!(read(&root, "b/one.md"), "[[d/x/old]]\n");

        // `read_move_journal` sees `live_hex == pending.post` -> collapses
        // `pending`, prunes retired `x/old`, keeps `d/x/old`, and confirms.
        let old_abs = root.0.join("a/p/old.md");
        let journal = read_move_journal(&root, "a/p/old.md", "d/x/old.md", &old_abs).unwrap();
        assert!(journal.confirmed.contains("b/one.md"));
        let entry = &journal.entries["b/one.md"];
        assert!(
            !entry.minted.contains_key("x/old"),
            "post-commit crash must collapse pending and prune retired x/old: {entry:?}"
        );
        assert_eq!(
            entry.minted.get("d/x/old").map(String::as_str),
            Some("d/x/old.md")
        );
        assert!(entry.pending.is_none());
    }

    /// PR #707 R2 older P1 (`relocate.rs:1743-1758,:1821,:2417`): an
    /// already-journaled file taking a non-minting (`disambig_items`) rewrite
    /// on retry must update its journal `post` digest so a later partial
    /// failure keeps it classified as `confirmed` rather than demoting it to
    /// `edited`.
    #[test]
    fn already_journaled_disambig_item_updates_post_on_partial_failure() {
        let (_tmp, root) = corpus(&[
            ("very-long-old/p/old.md", "# Old\n"),
            ("medium/c/other.md", "# Unmoved Other\n"),
            ("b/one.md", "[[p/old]]\n[[c/other]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        // Run 1: commits b/one.md (`[[x/old]]\n[[c/other]]\n`), aborts on b/two.md.
        let err1 = relocate_inner(&root, &args("very-long-old/p", "d/x"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict1\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n[[c/other]]\n");

        // Before Run 2: `very-long-old/p/c/other.md` (26 chars > 17 chars for
        // `medium/c/other.md`) is added; before the move `[[c/other]]` still
        // resolves to unmoved `medium/c/other.md`, while after the move
        // `d/x/c/other.md` (14 chars) would shadow it — forcing a pure
        // disambiguation rewrite `[[c/other]]` -> `[[medium/c/other]]` with
        // empty `minted` (`disambig_items`), while `b/two.md` conflicts.
        write(&root, "very-long-old/p/c/other.md", "# Moved Shadow\n");
        let err2 = relocate_inner(&root, &args("very-long-old/p", "d/x"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict2\n");
            }
        })
        .unwrap_err();
        assert_eq!(err2.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n[[medium/c/other]]\n");

        let old_abs = root.0.join("very-long-old/p");
        let journal = read_move_journal(&root, "very-long-old/p", "d/x", &old_abs).unwrap();
        assert!(
            journal.confirmed.contains("b/one.md"),
            "journaled disambig item must stay confirmed after partial failure: {journal:?}"
        );
        assert_eq!(
            journal.entries["b/one.md"]
                .minted
                .get("x/old")
                .map(String::as_str),
            Some("d/x/old.md")
        );
    }

    /// PR #707 R3 P1 (Option A fail-closed refusal): when an uncollapsed
    /// `pending` transition alters `minted` (including a destination change on
    /// an existing key) and an outside edit modifies the file before retry,
    /// `read_move_journal` must fail closed naming the path and journal file
    /// instead of silently guessing.
    #[test]
    fn uncollapsed_pending_with_outside_edit_fails_closed_when_minted_differs() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err1 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        write(&root, "x/old.md", "# Intruder\n");

        // Run 2 commits `b/one.md` (`[[d/x/old]]`) and crashes before collapse.
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
                assert!(
                    step != Step::Renaming,
                    "simulated post-commit crash before rename"
                );
            });
        }));
        assert!(crash.is_err());

        // Outside edit mutates `b/one.md` (`H2 -> H3`), making `live_hex`
        // match neither `post` nor `pending.post`.
        write(&root, "b/one.md", "[[d/x/old]]\n[[x/old]]\n");
        let err = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap_err();
        assert_eq!(err.code, ErrorCode::IoError);
        let msg = err.message.as_deref().unwrap_or("");
        assert!(
            msg.contains("b/one.md") && msg.contains(MOVE_JOURNAL_DIR),
            "fail-closed refusal must name path and journal: {msg}"
        );
        assert!(root.0.join("a/p/old.md").exists());
        assert_eq!(read(&root, "b/one.md"), "[[d/x/old]]\n[[x/old]]\n");

        // Tightening #1: a pending destination change on an existing key also
        // fails closed (full `BTreeMap` equality `M1' == M1`).
        let dest_change = resolve_pending_state(
            ".meridian/move-journal/test.json",
            "b/one.md",
            "h3",
            "h1",
            BTreeMap::from([("x/old".to_owned(), "d/x/old.md".to_owned())]),
            Some(PendingTransition {
                pre: Some("h1".to_owned()),
                post: "h2".to_owned(),
                minted: BTreeMap::from([("x/old".to_owned(), "e/x/old.md".to_owned())]),
                retired: BTreeSet::new(),
            }),
        );
        assert!(
            dest_change.is_err(),
            "dest change on existing key must fail closed"
        );
    }

    /// PR #707 R3 P1 companion: when an uncollapsed `pending` transition
    /// leaves `minted` identical (e.g. a non-minting `disambig_item` rewrite),
    /// an outside edit before retry still admits cleanly as `edited`.
    #[test]
    fn uncollapsed_pending_with_outside_edit_admits_when_minted_unchanged() {
        let (post, minted, confirmed) = resolve_pending_state(
            ".meridian/move-journal/test.json",
            "b/one.md",
            "h3",
            "h1",
            BTreeMap::from([("x/old".to_owned(), "d/x/old.md".to_owned())]),
            Some(PendingTransition {
                pre: Some("h1".to_owned()),
                post: "h2".to_owned(),
                minted: BTreeMap::new(),
                retired: BTreeSet::new(),
            }),
        )
        .unwrap();
        assert_eq!(post, "h1");
        assert!(!confirmed);
        assert_eq!(minted.get("x/old").map(String::as_str), Some("d/x/old.md"));
    }

    /// PR #707 R4 P1 (`relocate.rs:116-122,:245-286`): an admitted outside-edited
    /// resuming file (`H1_edit`) whose Run 2 upgrade crashes at
    /// `Step::JournalWritten` (before `commit_unsynced`) must match
    /// `pending.pre`, discard `pending`, stay `edited` with `M1`, and converge
    /// cleanly on Run 3 instead of hitting a false-positive Option A refusal.
    #[test]
    fn outside_edited_resuming_file_survives_pre_commit_crash_via_pending_pre() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err1 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n");

        // Outside edit produces `H1_edit` before Run 2, AND intruder creates
        // `x/old.md` so Run 2 plans an upgrade `H1_edit -> H2` retiring `x/old`.
        write(&root, "b/one.md", "[[x/old]]\n# note\n");
        write(&root, "x/old.md", "# Intruder\n");

        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
                assert!(
                    step != Step::JournalWritten,
                    "simulated crash after pre-commit journal write"
                );
            });
        }));
        assert!(crash.is_err());
        assert_eq!(read(&root, "b/one.md"), "[[x/old]]\n# note\n");

        // Run 3 sees `live_hex == pending.pre` (`H1_edit`), discards `pending`,
        // classifies `edited` with `M1`, and upgrades `[[x/old]]` -> `[[d/x/old]]`.
        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n# note\n",
            "untouched outside-edited resuming file must converge via pending.pre after crash"
        );
    }

    /// PR #707 R5 P1 (`relocate.rs:204-219,:373-377`): operator edits setting
    /// `"pending": null` (or `"pre": null` / `"retired": null`) must be treated
    /// as absent while preserving committed `(post, minted)`, and a malformed
    /// `"pending"` field must fail closed with `IoError` instead of silently
    /// dropping the entry.
    #[test]
    fn pending_null_clears_transition_and_malformed_pending_fails_closed() {
        let (_tmp, root) = corpus(&[
            ("a/p/old.md", "# Old\n"),
            ("b/one.md", "[[p/old]]\n"),
            ("b/two.md", "[[p/old]]\n"),
            ("z/old.md", "# Twin\n"),
        ]);
        let err1 = relocate_inner(&root, &args("a/p/old.md", "d/x/old.md"), &mut |step| {
            if step == Step::Landing {
                write(&root, "b/two.md", "[[p/old]]\n\n# Conflict\n");
            }
        })
        .unwrap_err();
        assert_eq!(err1.code, ErrorCode::IoError);
        write(&root, "x/old.md", "# Intruder\n");

        // Sub-case A: `"pre": null` and `"retired": null` parse as `None` / empty.
        let null_fields = serde_json::json!({
            "pending": {
                "pre": null,
                "post": "h2",
                "minted": { "d/x/old": "d/x/old.md" },
                "retired": null
            }
        });
        let null_obj = null_fields.as_object().unwrap();
        let parsed = parse_pending_transition("j.json", "b/one.md", null_obj)
            .unwrap()
            .expect("pending with null pre/retired parses as valid");
        assert!(parsed.pre.is_none());
        assert!(parsed.retired.is_empty());

        // Sub-case B: malformed `"pending"` fails closed instead of silently
        // stripping `b/one.md`'s committed `minted` entry.
        let jpath = root.0.join(move_journal_rel("a/p/old.md", "d/x/old.md"));
        let mut bad_val: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&jpath).unwrap()).unwrap();
        bad_val["entries"]["b/one.md"]["pending"] = serde_json::json!("typo");
        std::fs::write(&jpath, bad_val.to_string()).unwrap();

        let err_bad = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap_err();
        assert_eq!(err_bad.code, ErrorCode::IoError);
        let bad_msg = err_bad.message.as_deref().unwrap_or("");
        assert!(
            bad_msg.contains("b/one.md") && bad_msg.contains(MOVE_JOURNAL_DIR),
            "malformed pending must fail closed naming path and journal: {bad_msg}"
        );
        assert!(root.0.join("a/p/old.md").exists());

        // Sub-case C: operator clears `"pending"` with `"pending": null`
        // (e.g. `jq '.entries[p].pending = null'`) — committed `minted` stays
        // intact and upgrades `[[x/old]]` -> `[[d/x/old]]`.
        let mut null_val = bad_val;
        null_val["entries"]["b/one.md"]["pending"] = serde_json::Value::Null;
        std::fs::write(&jpath, null_val.to_string()).unwrap();

        let retry = relocate(&root, &args("a/p/old.md", "d/x/old.md")).unwrap();
        assert!(retry.applied);
        assert_eq!(
            read(&root, "b/one.md"),
            "[[d/x/old]]\n",
            "pending: null must preserve committed minted and upgrade [[x/old]] -> [[d/x/old]]"
        );
    }
}
