//! The `sql_worktree` op (`docs/wire-contract.md` § A.11.1): SQL answered over
//! another checkout of a held workspace, from the workspace's own projection
//! with the pages that differ laid over it.
//!
//! The checkout is read and nothing of it is kept: no workspace, no watch, no
//! engine, no cache. The overlay is connection-private and goes with the call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use model::catalog::{DocumentCatalog as _, NameCorpus};
use view::ViewError;
use view::store::{SqlOverlay, SqlRead, WorktreeDelta, name_keys};
use wire::{ErrorBody, ErrorCode, ResponseBody, SqlAnswer, SqlCol};

use crate::Registry;
use crate::engine::WorkspaceEngine;
use crate::sql_op::{io_error, store_error};

/// Member bytes of difference past which the op answers `over_limit` instead
/// of projecting: they are held for the length of the call.
const DIFFERENCE_LIMIT: usize = 64 * 1024 * 1024;

/// Pages parsed at a time while their names are read, wide enough for
/// `fs::build_corpus` to spread over its workers.
const PARSE_BATCH: usize = 256;

/// Answer `queries` over the checkout at `worktree`.
pub(crate) fn serve(
    registry: &Registry,
    ws: &Path,
    worktree: &Path,
    queries: &[String],
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    if !worktree.is_absolute() || !worktree.is_dir() {
        let mut error = ErrorBody::new(ErrorCode::BadPath);
        error.path = Some(wire::Path(worktree.display().to_string()));
        error.message = Some("`worktree` must be the absolute path of a directory".to_owned());
        return Err(Box::new(error));
    }
    crate::server::cold_gate_wire(registry, ws)?;
    let reading = Reading::take(registry, ws, worktree)?;
    serve_reading(registry, ws, reading, queries, caller_left, peer_pid)
}

/// Answer `queries` over a checkout already read. The generation is taken here
/// and synced through `sql_op::warm_and_open_read`, which never moves the
/// shared store back to an older generation; every walk of the worktree
/// (including the `.base` plane and link fallback index) finished in `Reading`
/// before the store read is opened.
fn serve_reading(
    registry: &Registry,
    ws: &Path,
    mut reading: Reading,
    queries: &[String],
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    if reading.over_limit {
        return Ok(over_limit(reading.fingerprint, reading.differing));
    }
    let Some((engine, held)) =
        crate::sql_op::warm_and_open_read(registry, ws, caller_left, peer_pid)?
    else {
        return Err(io_error("the caller left before the sync".to_owned()));
    };
    let difference = Difference::between(&mut reading, &engine, caller_left)?;
    if difference.over_limit {
        return Ok(over_limit(reading.fingerprint, difference.differing));
    }

    let projecting = timing::phase("sql.worktree.project");
    let mut overlay = difference.lay_over(registry, &engine, &held.read, &reading)?;
    projecting.stop();
    let querying = timing::phase("sql.query");
    let mut answers = Vec::with_capacity(queries.len());
    for query in queries {
        // A statement that moved state past its rollback spends the
        // overlay; the next one gets a fresh one over the same reading.
        if overlay.spent() {
            overlay = difference.lay_over(registry, &engine, &held.read, &reading)?;
        }
        let result = overlay
            .run_until(query, caller_left)
            .map_err(|e| store_error("cannot query the sql cache", e))?;
        if let Err(ref message) = result
            && view::store::is_memory_limit_message(message)
        {
            return Err(io_error(format!(
                "the held sql store ran out of memory: {message}"
            )));
        }
        answers.push(answer(result));
    }
    querying.stop();
    Ok(ResponseBody::SqlWorktree {
        worktree_fingerprint: reading.fingerprint,
        differing: difference.differing,
        over_limit: false,
        answers,
    })
}

fn over_limit(worktree_fingerprint: String, differing: u64) -> ResponseBody {
    ResponseBody::SqlWorktree {
        worktree_fingerprint,
        differing,
        over_limit: true,
        answers: Vec::new(),
    }
}

type Rows = (Vec<view::store::ColMeta>, Vec<Vec<serde_json::Value>>);

fn answer(result: Result<Rows, String>) -> SqlAnswer {
    let (columns, rows, error) = match result {
        Ok((columns, rows)) => (columns, rows, None),
        Err(message) => (Vec::new(), Vec::new(), Some(message)),
    };
    SqlAnswer {
        columns: columns
            .into_iter()
            .map(|c| SqlCol {
                name: c.name,
                ty: c.ty,
            })
            .collect(),
        row_count: u64::try_from(rows.len()).unwrap_or(u64::MAX),
        rows,
        error,
    }
}

/// The worktree's hash-domain leaves: either a full snapshot map (fallback
/// path) or a sparse delta over the bound workspace's generation taken during
/// `Reading::take` (linked git worktree fast path).
enum ReadingLeaves {
    Full(BTreeMap<PathBuf, [u8; 32]>),
    GitDelta {
        base_engine: Arc<WorkspaceEngine>,
        delta: BTreeMap<PathBuf, Option<[u8; 32]>>,
    },
}

/// A checkout as it was read: its leaves (full or git-delta), the bytes of
/// members that differed, its `.base` plane, and its out-of-domain link
/// fallback index — all gathered before any store read is opened.
struct Reading {
    root: fs::WorkspaceRoot,
    domain: fs::domain::Domain,
    fingerprint: String,
    leaves: ReadingLeaves,
    kept: BTreeMap<PathBuf, Vec<u8>>,
    /// The checkout's own `.base` plane.
    base: fs::base::BaseSnapshot,
    /// The checkout's own out-of-domain link fallback index (built or patched
    /// before `held.read` is opened so `lay_over` never walks the worktree).
    fallback_index: Arc<fs::domain::FallbackIndex>,
    differing: u64,
    over_limit: bool,
    #[cfg(test)]
    hashed_members: usize,
    #[cfg(test)]
    patched_base: bool,
    #[cfg(test)]
    patched_fallback: bool,
}

impl Reading {
    /// Read the checkout at `worktree`. For a linked git worktree of `ws` with
    /// an identical hash domain, asks git for candidate differences and reads
    /// and hashes only those paths; otherwise walks and hashes the whole tree.
    fn take(registry: &Registry, ws: &Path, worktree: &Path) -> Result<Self, Box<ErrorBody>> {
        let reading = timing::phase("sql.worktree.read");
        if let Some(fast) = Self::take_git_worktree(registry, ws, worktree)? {
            reading.stop();
            return Ok(fast);
        }
        let full = Self::take_full(registry, ws, worktree)?;
        reading.stop();
        Ok(full)
    }

    /// Fallback full-tree reading when `worktree` is not a linked git worktree
    /// of `ws` or its hash domain differs.
    fn take_full(registry: &Registry, ws: &Path, worktree: &Path) -> Result<Self, Box<ErrorBody>> {
        let (_, engine) = registry
            .warm_generation(ws)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let root = fs::WorkspaceRoot(worktree.to_path_buf());
        let (moved, held) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let snapshot = fs::domain_snapshot_kept(&root, |rel, digest, len| {
            if engine.leaves.get(rel) == Some(digest) {
                return false;
            }
            moved.fetch_add(1, Ordering::Relaxed);
            held.fetch_add(len, Ordering::Relaxed).saturating_add(len) <= DIFFERENCE_LIMIT
        })
        .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
        let domain = snapshot.scope.domain;
        let over_limit = held.into_inner() > DIFFERENCE_LIMIT;
        #[cfg(test)]
        let hashed_members = snapshot.leaves.len();
        // Past the limit nothing is projected, so nothing asks for the planes.
        let (base, fallback_index) = if over_limit {
            (
                fs::base::BaseSnapshot {
                    members: Vec::new(),
                    fold: String::new(),
                    complete: false,
                },
                Arc::new(fs::domain::FallbackIndex::default()),
            )
        } else {
            let base = fs::base::base_snapshot_under(&root, &domain)
                .map_err(|e| io_error(format!("cannot walk the base plane: {e}")))?;
            let fallback = Arc::new(
                fs::domain::try_build_fallback_index(&root, &domain)
                    .map_err(|e| crate::server::warm_err_to_wire(&e))?,
            );
            (base, fallback)
        };
        let gone = gone(&engine, &snapshot.leaves).len();
        Ok(Self {
            root,
            domain,
            fingerprint: snapshot.root.0,
            leaves: ReadingLeaves::Full(snapshot.leaves),
            kept: snapshot.kept.into_iter().collect(),
            base,
            fallback_index,
            differing: u64::try_from(moved.into_inner() + gone).unwrap_or(u64::MAX),
            over_limit,
            #[cfg(test)]
            hashed_members,
            #[cfg(test)]
            patched_base: false,
            #[cfg(test)]
            patched_fallback: false,
        })
    }

    /// Fast path for a linked git worktree of `ws`: asks git for paths that
    /// differ between the two checkouts (HEAD diff + dirty/untracked/ignored
    /// status in each + any workspace generation moves while git ran) and
    /// hashes only those candidates, patching `.base` and `FallbackIndex` from
    /// `ws`'s cached planes. Returns `Ok(None)` to fall back to `take_full`
    /// whenever any precondition does not hold.
    #[expect(
        clippy::too_many_lines,
        reason = "single linear fast-path sequence: preconditions, parallel git probes, candidate hashing, plane patching"
    )]
    fn take_git_worktree(
        registry: &Registry,
        ws: &Path,
        worktree: &Path,
    ) -> Result<Option<Self>, Box<ErrorBody>> {
        let Some(git_ctx) = GitWorktreeContext::probe(ws, worktree) else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(hook) = tests::take_after_git_probe_hook() {
            hook();
        }
        let held_root = fs::WorkspaceRoot(ws.to_path_buf());
        let worktree_root = fs::WorkspaceRoot(worktree.to_path_buf());
        let Ok(held_scope) = fs::domain::Scope::load(&held_root) else {
            return Ok(None);
        };
        let worktree_scope = fs::domain::Scope::load(&worktree_root)
            .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
        if held_scope != worktree_scope {
            return Ok(None);
        }
        let domain = worktree_scope.domain;

        // Capture the bound workspace's generation and cached secondary planes
        // BEFORE probing git status on `ws` so any concurrent write in `ws`
        // during the probe is detected after the probe finishes.
        let (_, base_engine) = registry
            .warm_generation(ws)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let barrier_before = registry.cookie_barrier(ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        if let Err(err) = fs::caller::check() {
            return Err(crate::server::warm_err_to_wire(&err));
        }
        let before_seen = barrier_before == Some(crate::feed::CookieOutcome::Seen);
        let ws_base_before = if before_seen {
            match registry.base_walk_with_barrier(ws, &domain, barrier_before, false) {
                Ok(Some(b)) if b.complete => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                    return Err(crate::server::warm_err_to_wire(&e));
                }
                Ok(_) | Err(_) => None,
            }
        } else {
            None
        };
        let ws_fallback_before = if before_seen {
            match registry.exclusion_index_with_barrier(ws, &domain, barrier_before, false) {
                Ok(Some(fb)) if fb.complete() => Some(fb),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                    return Err(crate::server::warm_err_to_wire(&e));
                }
                Ok(_) | Err(_) => None,
            }
        } else {
            None
        };

        // Run git status on both checkouts and HEAD diff in parallel.
        let git_probe = timing::phase("sql.worktree.git_diff");
        let (held_status, worktree_status, head_diff) = std::thread::scope(|s| {
            let held_thread = s.spawn(|| git_status_paths(ws, &git_ctx.prefix));
            let worktree_thread = s.spawn(|| git_status_paths(worktree, &git_ctx.prefix));
            let diff_thread = s.spawn(|| {
                if git_ctx.ws_head == git_ctx.wt_head {
                    Some(Vec::new())
                } else {
                    git_diff_names(ws, &git_ctx.ws_head, &git_ctx.wt_head, &git_ctx.prefix)
                }
            });
            (
                held_thread.join().ok().flatten(),
                worktree_thread.join().ok().flatten(),
                diff_thread.join().ok().flatten(),
            )
        });
        git_probe.stop();

        let (Some(held_status), Some(worktree_status), Some(head_diff)) =
            (held_status, worktree_status, head_diff)
        else {
            return Ok(None);
        };
        // If either checkout's HEAD moved while we ran `git status`, fall back
        // so we never mix one HEAD's diff with another HEAD's status.
        if git_rev_parse_head(ws).as_deref() != Some(git_ctx.ws_head.as_str())
            || git_rev_parse_head(worktree).as_deref() != Some(git_ctx.wt_head.as_str())
        {
            return Ok(None);
        }

        // Re-check `ws`'s generation after `git status` to catch any file
        // written in `ws` between `base_engine` and `git status`.
        let (_, after_engine) = registry
            .warm_generation(ws)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let mut candidate_files: BTreeSet<PathBuf> = BTreeSet::new();
        let mut candidate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        candidate_files.extend(head_diff);
        candidate_files.extend(held_status.files);
        candidate_dirs.extend(held_status.dirs);
        candidate_files.extend(worktree_status.files);
        candidate_dirs.extend(worktree_status.dirs);

        let base_engine = if after_engine.at_fingerprint == base_engine.at_fingerprint {
            base_engine
        } else {
            let Some(moved) = after_engine.changed_paths_since(&base_engine.at_fingerprint.0)
            else {
                return Ok(None);
            };
            for rel in moved {
                candidate_files.insert(PathBuf::from(rel));
            }
            after_engine
        };

        #[cfg(test)]
        if let Some(hook) = tests::take_after_engine_capture_hook() {
            hook();
        }

        // Expand any candidate directory (untracked/ignored dirs, or a path
        // that changed type between file and dir) into hash-domain members.
        // Bound-workspace members come exclusively from the immutable
        // `base_engine.leaves` snapshot (O(log N + k), never walking live
        // `held_root` on disk).
        let mut member_candidates: BTreeSet<PathBuf> = BTreeSet::new();
        let mut extra_dirs: Vec<PathBuf> = Vec::new();
        for rel in &candidate_files {
            let wt_is_dir = std::fs::symlink_metadata(worktree_root.0.join(rel))
                .is_ok_and(|meta| meta.file_type().is_dir());
            if wt_is_dir {
                extra_dirs.push(rel.clone());
            }
            if !wt_is_dir && domain.contains(rel) {
                member_candidates.insert(rel.clone());
            }
            for (leaf, _) in base_engine
                .leaves
                .range_from(rel.as_path())
                .take_while(|(p, _)| p.starts_with(rel))
            {
                member_candidates.insert(leaf.clone());
            }
        }
        candidate_dirs.extend(extra_dirs);
        for dir in &candidate_dirs {
            for (leaf, _) in base_engine
                .leaves
                .range_from(dir.as_path())
                .take_while(|(p, _)| p.starts_with(dir))
            {
                member_candidates.insert(leaf.clone());
            }
            let hashable = worktree_dir_is_hashable(&worktree_root.0, &domain, dir)
                .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
            if hashable {
                let worktree_members = fs::hash_domain_under(&worktree_root, &domain, dir)
                    .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
                member_candidates.extend(worktree_members);
            }
        }

        // Read and hash ONLY `member_candidates` in `worktree`.
        let hash_span = timing::phase("sql.worktree.hash_candidates");
        let mut delta: BTreeMap<PathBuf, Option<[u8; 32]>> = BTreeMap::new();
        let mut kept: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        let mut moved = 0usize;
        let mut gone_count = 0usize;
        let mut held_bytes = 0usize;
        let mut hashed_count = 0usize;
        for rel in &member_candidates {
            if domain.contains(rel) && fs::regular_file_without_symlinks(&worktree_root.0, rel) {
                let Some(bytes) = fs::read_member_nofollow(&worktree_root.0, rel)
                    .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?
                else {
                    if base_engine.leaves.contains_key(rel) {
                        delta.insert(rel.clone(), None);
                        gone_count += 1;
                    }
                    continue;
                };
                hashed_count += 1;
                let digest = model::leaf_digest(&bytes);
                if base_engine.leaves.get(rel) == Some(&digest) {
                    continue;
                }
                delta.insert(rel.clone(), Some(digest));
                moved += 1;
                held_bytes = held_bytes.saturating_add(bytes.len());
                if held_bytes <= DIFFERENCE_LIMIT {
                    kept.insert(rel.clone(), bytes);
                }
            } else if base_engine.leaves.contains_key(rel) {
                delta.insert(rel.clone(), None);
                gone_count += 1;
            }
        }
        hash_span.stop();
        let over_limit = held_bytes > DIFFERENCE_LIMIT;

        // Compute `worktree_fingerprint` in O(|delta| * depth) using `ws`'s
        // resident merkle tree when available, falling back to flat fold.
        let fingerprint = if delta.is_empty() {
            base_engine.at_fingerprint.0.clone()
        } else if let Some(fp) =
            registry.overlay_worktree_fingerprint(ws, &base_engine.at_fingerprint, &delta)
        {
            fp.0
        } else {
            fold_with_delta(&base_engine.leaves, &delta, domain.version()).0
        };

        // Patch `.base` and `FallbackIndex` from `ws`'s cached planes (all
        // BEFORE `held.read` is opened). Verify `ws`'s planes did not move
        // while `git status` ran; fall back to walking `worktree` if absent,
        // incomplete, or moved.
        let (base, fallback_index, patched_base, patched_fallback) = if over_limit {
            (
                fs::base::BaseSnapshot {
                    members: Vec::new(),
                    fold: String::new(),
                    complete: false,
                },
                Arc::new(fs::domain::FallbackIndex::default()),
                false,
                false,
            )
        } else {
            let need_after = ws_base_before.is_some() || ws_fallback_before.is_some();
            let barrier_after = if need_after {
                let outcome = registry.cookie_barrier(ws, crate::registry::DOOR_COOKIE_TIMEOUT);
                if let Err(err) = fs::caller::check() {
                    return Err(crate::server::warm_err_to_wire(&err));
                }
                outcome
            } else {
                None
            };
            let after_seen = barrier_after == Some(crate::feed::CookieOutcome::Seen);
            let ws_base_after = if after_seen && ws_base_before.is_some() {
                match registry.base_walk_with_barrier(ws, &domain, barrier_after, false) {
                    Ok(Some(b)) => Some(b),
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                        return Err(crate::server::warm_err_to_wire(&e));
                    }
                    Ok(None) | Err(_) => None,
                }
            } else {
                None
            };
            let ws_fallback_after = if after_seen && ws_fallback_before.is_some() {
                match registry.exclusion_index_with_barrier(ws, &domain, barrier_after, false) {
                    Ok(Some(fb)) => Some(fb),
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                        return Err(crate::server::warm_err_to_wire(&e));
                    }
                    Ok(None) | Err(_) => None,
                }
            } else {
                None
            };

            let base_stable = match (&ws_base_before, &ws_base_after) {
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) && a.complete => Some(a),
                _ => None,
            };
            let patched_base = base_stable.is_some();
            let base = if let Some(ws_base) = base_stable {
                let mut base_dirty: BTreeSet<PathBuf> = BTreeSet::new();
                let mut base_removed: BTreeSet<PathBuf> = BTreeSet::new();
                for rel in &candidate_files {
                    if rel.extension().is_some_and(|e| e == "base") {
                        base_dirty.insert(rel.clone());
                        base_removed.insert(rel.clone());
                    }
                }
                for dir in &candidate_dirs {
                    base_removed.insert(dir.clone());
                    for found in fs::base::base_files_under(&worktree_root, &domain, dir) {
                        base_dirty.insert(found);
                    }
                }
                fs::base::patch_base_snapshot(
                    &worktree_root,
                    &domain,
                    ws_base,
                    &base_dirty,
                    &base_removed,
                )
                .unwrap_or_else(|| (**ws_base).clone())
            } else {
                fs::base::base_snapshot_under(&worktree_root, &domain)
                    .map_err(|e| io_error(format!("cannot walk the base plane: {e}")))?
            };

            let fallback_stable = match (&ws_fallback_before, &ws_fallback_after) {
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) && a.complete() => Some(a),
                _ => None,
            };
            let patched_fallback = fallback_stable.is_some();
            let fallback_index = if let Some(ws_fb) = fallback_stable {
                let mut fb_dirty: BTreeSet<PathBuf> = candidate_files.clone();
                let mut fb_removed: BTreeSet<PathBuf> = candidate_files.clone();
                for dir in &candidate_dirs {
                    fb_removed.insert(dir.clone());
                    for found in fs::domain::excluded_files_under(&worktree_root, &domain, dir) {
                        fb_dirty.insert(found);
                    }
                }
                ws_fb
                    .patch(&worktree_root, &domain, &fb_dirty, &fb_removed)
                    .map_or_else(|| Arc::clone(ws_fb), Arc::new)
            } else {
                Arc::new(
                    fs::domain::try_build_fallback_index(&worktree_root, &domain)
                        .map_err(|e| crate::server::warm_err_to_wire(&e))?,
                )
            };
            (base, fallback_index, patched_base, patched_fallback)
        };

        #[cfg(not(test))]
        let _ = (hashed_count, patched_base, patched_fallback);
        Ok(Some(Self {
            root: worktree_root,
            domain,
            fingerprint,
            leaves: ReadingLeaves::GitDelta { base_engine, delta },
            kept,
            base,
            fallback_index,
            differing: u64::try_from(moved + gone_count).unwrap_or(u64::MAX),
            over_limit,
            #[cfg(test)]
            hashed_members: hashed_count,
            #[cfg(test)]
            patched_base,
            #[cfg(test)]
            patched_fallback,
        }))
    }

    /// The bytes of a member at its leaf: kept when it was read, or read again
    /// when the workspace has moved away from it since.
    fn bytes(&mut self, rel: &Path, leaf: &[u8; 32]) -> Result<Vec<u8>, Box<ErrorBody>> {
        if let Some(bytes) = self.kept.remove(rel) {
            return Ok(bytes);
        }
        let refuse = |why: String| {
            io_error(format!(
                "cannot read the worktree: {}: {why}",
                rel.display()
            ))
        };
        let bytes = fs::read_member_nofollow(&self.root.0, rel)
            .map_err(|e| refuse(e.to_string()))?
            .ok_or_else(|| refuse("it left while it was read".to_owned()))?;
        if model::leaf_digest(&bytes) != *leaf {
            return Err(refuse("it changed while it was read".to_owned()));
        }
        Ok(bytes)
    }
}

/// Flat fallback fold when `ws`'s resident merkle tree moved past `base_engine`.
fn fold_with_delta(
    base_leaves: &model::Leaves,
    delta: &BTreeMap<PathBuf, Option<[u8; 32]>>,
    domain_version: u32,
) -> model::MerkleRoot {
    let mut merged: BTreeMap<&Path, [u8; 32]> =
        base_leaves.iter().map(|(p, d)| (p.as_path(), *d)).collect();
    for (rel, val) in delta {
        match val {
            Some(d) => {
                merged.insert(rel.as_path(), *d);
            }
            None => {
                merged.remove(rel.as_path());
            }
        }
    }
    let refs: Vec<(&[u8], [u8; 32])> = merged.iter().map(|(p, d)| (fs::hash_name(p), *d)).collect();
    fs::served_root(&refs, domain_version)
}

/// Verified preconditions for the linked-git-worktree fast path.
struct GitWorktreeContext {
    prefix: String,
    ws_head: String,
    wt_head: String,
}

struct GitStatusPaths {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl GitWorktreeContext {
    fn probe(ws: &Path, worktree: &Path) -> Option<Self> {
        let (held_info, worktree_info) = std::thread::scope(|s| {
            let held_thread = s.spawn(|| git_checkout_info(ws));
            let worktree_thread = s.spawn(|| git_checkout_info(worktree));
            (
                held_thread.join().ok().flatten(),
                worktree_thread.join().ok().flatten(),
            )
        });
        let (held_info, worktree_info) = (held_info?, worktree_info?);
        if held_info.common_dir != worktree_info.common_dir {
            return None;
        }
        if held_info.prefix != worktree_info.prefix {
            return None;
        }
        // Bail out on sparse checkout, per-worktree config, or submodules so
        // the full walk handles non-standard layouts conservatively.
        for (dir, info) in [(ws, &held_info), (worktree, &worktree_info)] {
            if info.git_dir.join("info/sparse-checkout").exists()
                || info.git_dir.join("config.worktree").exists()
                || info.toplevel.join(".gitmodules").exists()
                || git_sparse_checkout_enabled(dir)
            {
                return None;
            }
        }
        Some(Self {
            prefix: held_info.prefix,
            ws_head: held_info.head,
            wt_head: worktree_info.head,
        })
    }
}

struct GitCheckoutInfo {
    common_dir: PathBuf,
    git_dir: PathBuf,
    toplevel: PathBuf,
    prefix: String,
    head: String,
}

fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir);
    cmd
}

fn git_checkout_info(dir: &Path) -> Option<GitCheckoutInfo> {
    let out = git_cmd(dir)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
            "--show-toplevel",
            "--show-prefix",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let mut lines = text.lines();
    let common_raw = lines.next()?;
    let git_raw = lines.next()?;
    let top_raw = lines.next()?;
    let prefix = lines.next()?.to_owned();
    let head = lines.next()?.trim().to_owned();
    if head.is_empty() {
        return None;
    }
    let common_dir = std::fs::canonicalize(common_raw).ok()?;
    let git_dir = std::fs::canonicalize(git_raw).ok()?;
    let toplevel = std::fs::canonicalize(top_raw).ok()?;
    Some(GitCheckoutInfo {
        common_dir,
        git_dir,
        toplevel,
        prefix,
        head,
    })
}

fn git_rev_parse_head(dir: &Path) -> Option<String> {
    let out = git_cmd(dir).args(["rev-parse", "HEAD"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let head = std::str::from_utf8(&out.stdout).ok()?.trim().to_owned();
    (!head.is_empty()).then_some(head)
}

fn git_sparse_checkout_enabled(dir: &Path) -> bool {
    let Ok(out) = git_cmd(dir)
        .args(["config", "--get", "--bool", "core.sparseCheckout"])
        .output()
    else {
        return true;
    };
    out.status.success() && std::str::from_utf8(&out.stdout).is_ok_and(|s| s.trim() == "true")
}

fn strip_repo_prefix(path: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(path.to_owned());
    }
    path.strip_prefix(prefix).map(str::to_owned)
}

fn git_diff_names(dir: &Path, from: &str, to: &str, prefix: &str) -> Option<Vec<PathBuf>> {
    let out = git_cmd(dir)
        .args(["diff", "--no-renames", "--name-only", "-z", from, to])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut paths = Vec::new();
    for raw in out.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(raw).ok()?;
        if let Some(rel) = strip_repo_prefix(s, prefix)
            && !rel.is_empty()
        {
            paths.push(PathBuf::from(rel));
        }
    }
    Some(paths)
}

/// True iff every component of `rel` is a normal, non-dot, non-pruned
/// directory under `worktree_root` without following any symlink.
///
/// Returns `Ok(false)` for dot-segments, `domain.prunes_dir` ancestors,
/// missing components (`NotFound`), or non-directory/symlink components
/// (`NotADirectory`, regular files, symlinks, symlink loops) so
/// `fs::hash_domain_under` never walks outside the hash domain, follows a
/// symlink, or fails on an ancestor that changed type. Propagates real I/O
/// errors (`EACCES`, `EIO`) on in-domain ancestors.
fn worktree_dir_is_hashable(
    worktree_root: &Path,
    domain: &fs::domain::Domain,
    rel: &Path,
) -> std::io::Result<bool> {
    let mut rel_prefix = PathBuf::new();
    let mut abs_cursor = worktree_root.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(seg) = comp else {
            return Ok(false);
        };
        if fs::domain::dot_segment(&seg.to_string_lossy()) {
            return Ok(false);
        }
        rel_prefix.push(seg);
        if domain.prunes_dir(&rel_prefix) {
            return Ok(false);
        }
        abs_cursor.push(seg);
        match std::fs::symlink_metadata(&abs_cursor) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Ok(false),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn git_status_paths(dir: &Path, prefix: &str) -> Option<GitStatusPaths> {
    let out = git_cmd(dir)
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignored=matching",
            "-z",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut iter = out.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        if entry.len() < 4 || entry[2] != b' ' {
            return None;
        }
        let x = entry[0];
        let y = entry[1];
        let path_str = std::str::from_utf8(&entry[3..]).ok()?;
        if !push_status_path(path_str, prefix, &mut files, &mut dirs) {
            return None;
        }
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let orig = iter.next()?;
            let orig_str = std::str::from_utf8(orig).ok()?;
            if !push_status_path(orig_str, prefix, &mut files, &mut dirs) {
                return None;
            }
        }
    }
    Some(GitStatusPaths { files, dirs })
}

/// Returns `false` when an untracked or ignored directory entry equals or
/// encloses a non-empty workspace `prefix` (so `git status` collapsed changes
/// inside the workspace and the caller must fall back to a full walk).
fn push_status_path(
    raw: &str,
    prefix: &str,
    files: &mut Vec<PathBuf>,
    dirs: &mut Vec<PathBuf>,
) -> bool {
    if !prefix.is_empty() && raw.ends_with('/') && prefix.starts_with(raw) {
        return false;
    }
    let Some(rel) = strip_repo_prefix(raw, prefix) else {
        return true;
    };
    if let Some(trimmed) = rel.strip_suffix('/') {
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed));
        }
    } else if !rel.is_empty() {
        files.push(PathBuf::from(rel));
    }
    true
}

/// The members of `engine` that `leaves` lacks.
fn gone(engine: &WorkspaceEngine, leaves: &BTreeMap<PathBuf, [u8; 32]>) -> Vec<String> {
    engine
        .leaves
        .keys()
        .filter(|rel| !leaves.contains_key(*rel))
        .filter_map(|rel| rel.to_str().map(str::to_owned))
        .collect()
}

/// Compare a worktree's `GitDelta` (against `base_engine`) to `engine` in
/// `O(|delta|)` when `engine` is `base_engine`, or `O(|delta| + |moved|)` via
/// `engine.changed_paths_since` when `ws` moved between `Reading::take` and
/// `serve_reading`.
fn diff_git_delta(
    base_engine: &WorkspaceEngine,
    delta: &BTreeMap<PathBuf, Option<[u8; 32]>>,
    engine: &WorkspaceEngine,
) -> (Vec<String>, Vec<(PathBuf, [u8; 32])>) {
    let mut gone_paths = Vec::new();
    let mut changed = Vec::new();
    if std::ptr::eq(base_engine, engine) {
        for (rel, wt_leaf) in delta {
            match wt_leaf {
                Some(leaf) => {
                    if engine.leaves.get(rel) != Some(leaf) {
                        changed.push((rel.clone(), *leaf));
                    }
                }
                None => {
                    if engine.leaves.contains_key(rel)
                        && let Some(path) = rel.to_str()
                    {
                        gone_paths.push(path.to_owned());
                    }
                }
            }
        }
        return (gone_paths, changed);
    }

    let wt_leaf_of = |rel: &Path| -> Option<[u8; 32]> {
        match delta.get(rel) {
            Some(v) => *v,
            None => base_engine.leaves.get(rel).copied(),
        }
    };

    if let Some(moved) = engine.changed_paths_since(&base_engine.at_fingerprint.0) {
        let mut candidates: BTreeSet<PathBuf> = delta.keys().cloned().collect();
        for p in moved {
            candidates.insert(PathBuf::from(p));
        }
        for rel in candidates {
            let wt_leaf = wt_leaf_of(&rel);
            let eng_leaf = engine.leaves.get(&rel).copied();
            if wt_leaf == eng_leaf {
                continue;
            }
            match wt_leaf {
                Some(leaf) => changed.push((rel, leaf)),
                None => {
                    if eng_leaf.is_some()
                        && let Some(path) = rel.to_str()
                    {
                        gone_paths.push(path.to_owned());
                    }
                }
            }
        }
        return (gone_paths, changed);
    }

    // Fallback when `engine`'s delta chain overflowed between `Reading::take`
    // and `serve_reading`: compare every key present in either generation.
    let mut all_keys: BTreeSet<PathBuf> = delta.keys().cloned().collect();
    all_keys.extend(base_engine.leaves.keys().cloned());
    all_keys.extend(engine.leaves.keys().cloned());
    for rel in all_keys {
        let wt_leaf = wt_leaf_of(&rel);
        let eng_leaf = engine.leaves.get(&rel).copied();
        if wt_leaf == eng_leaf {
            continue;
        }
        match wt_leaf {
            Some(leaf) => changed.push((rel, leaf)),
            None => {
                if eng_leaf.is_some()
                    && let Some(path) = rel.to_str()
                {
                    gone_paths.push(path.to_owned());
                }
            }
        }
    }
    (gone_paths, changed)
}

/// What a checkout carries differently from a generation.
struct Difference {
    differing: u64,
    over_limit: bool,
    /// The bytes of every page to project from the checkout.
    pages: BTreeMap<String, Vec<u8>>,
    /// The keys of `pages`.
    changed: BTreeSet<String>,
    /// Pages of the generation that answer no row in the checkout.
    removed: BTreeSet<String>,
    /// Names and aliases that came or went.
    names: BTreeSet<String>,
    /// The checkout's name index.
    index: model::CorpusIndex,
    /// The mount roots the checkout's pages can address.
    roots: BTreeSet<addr::MountName>,
}

impl Difference {
    /// What `reading` carries differently from `engine`.
    fn between(
        reading: &mut Reading,
        engine: &WorkspaceEngine,
        caller_left: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, Box<ErrorBody>> {
        let leaves = std::mem::replace(&mut reading.leaves, ReadingLeaves::Full(BTreeMap::new()));
        let (gone_paths, changed_leaves) = match leaves {
            ReadingLeaves::Full(full) => {
                let gone_paths = gone(engine, &full);
                let changed_leaves: Vec<(PathBuf, [u8; 32])> = full
                    .into_iter()
                    .filter(|(rel, leaf)| engine.leaves.get(rel) != Some(leaf))
                    .collect();
                (gone_paths, changed_leaves)
            }
            ReadingLeaves::GitDelta { base_engine, delta } => {
                diff_git_delta(&base_engine, &delta, engine)
            }
        };
        let mut differing = gone_paths.len();
        let mut held = 0usize;
        let mut kept: Vec<(String, Vec<u8>)> = Vec::new();
        for (rel, leaf) in &changed_leaves {
            differing += 1;
            if held > DIFFERENCE_LIMIT {
                continue;
            }
            if caller_left() {
                return Err(io_error("the caller left before projection".to_owned()));
            }
            let bytes = reading.bytes(rel, leaf)?;
            held = held.saturating_add(bytes.len());
            if let Some(path) = rel.to_str() {
                kept.push((path.to_owned(), bytes));
            }
        }
        let mut out = Difference {
            differing: u64::try_from(differing).unwrap_or(u64::MAX),
            over_limit: held > DIFFERENCE_LIMIT,
            pages: BTreeMap::new(),
            changed: BTreeSet::new(),
            removed: BTreeSet::new(),
            names: BTreeSet::new(),
            index: (*engine.index).clone(),
            roots: engine.link_roots(),
        };
        if out.over_limit {
            return Ok(out);
        }
        for path in gone_paths {
            out.remove(engine, path);
        }
        for batch in kept.chunks(PARSE_BATCH) {
            if caller_left() {
                return Err(io_error("the caller left during projection".to_owned()));
            }
            let (_, docs, unserved) = fs::build_corpus(batch.to_vec());
            for (path, doc) in &docs {
                out.put(engine, path, doc);
            }
            // A member that is not text serves no rows, here as in a build.
            for path in unserved.into_keys() {
                out.remove(engine, path);
            }
        }
        out.pages = kept
            .into_iter()
            .filter(|(path, _)| out.changed.contains(path))
            .collect();
        let base_secondary = engine.index.secondary_prefixes();
        let live_secondary = reading.domain.secondary_prefixes();
        if base_secondary != live_secondary {
            let old_set: BTreeSet<&str> = base_secondary.iter().map(String::as_str).collect();
            let new_set: BTreeSet<&str> = live_secondary.iter().map(String::as_str).collect();
            let toggled: Vec<&str> = old_set.symmetric_difference(&new_set).copied().collect();
            for (path, _) in engine.revisions() {
                if toggled.iter().any(|p| path.starts_with(p)) {
                    out.names.extend(name_keys(path));
                    if let Some(aliases) = engine.aliases_of(path) {
                        out.names.extend(aliases.iter().cloned());
                    }
                }
            }
        }
        if out.index.secondary_prefixes() != live_secondary {
            out.index.set_secondary_prefixes(live_secondary);
        }
        Ok(out)
    }

    fn put(&mut self, engine: &WorkspaceEngine, path: &str, doc: &model::Document) {
        let current = model::doc_aliases(doc);
        if engine.revision(path).is_some() {
            let prior = engine.aliases_of(path).unwrap_or_default().into_owned();
            let (old, new): (BTreeSet<_>, BTreeSet<_>) = (
                prior.iter().cloned().collect(),
                current.iter().cloned().collect(),
            );
            self.names.extend(old.symmetric_difference(&new).cloned());
            self.index.replace_aliases(path, &prior, current);
        } else {
            self.names.extend(name_keys(path));
            self.names.extend(current);
            self.index.insert_ordered(path, doc);
        }
        self.roots.extend(model::catalog::link_roots(doc));
        self.changed.insert(path.to_owned());
    }

    fn remove(&mut self, engine: &WorkspaceEngine, path: String) {
        if engine.revision(&path).is_none() {
            return;
        }
        let aliases = engine.aliases_of(&path).unwrap_or_default().into_owned();
        self.names.extend(name_keys(&path));
        self.index.remove_aliases(&path, &aliases);
        self.names.extend(aliases);
        self.removed.insert(path);
    }

    /// Lay this difference over `read`, the pinned generation of `engine`.
    fn lay_over(
        &self,
        registry: &Registry,
        engine: &WorkspaceEngine,
        read: &SqlRead,
        reading: &Reading,
    ) -> Result<SqlOverlay, Box<ErrorBody>> {
        let mounts = wire_serve::mount_corpus::load_mounts_for_from(&self.roots, &|mounted| {
            registry.mounted_corpus(mounted)
        });
        let rooted = mounts.rooted_catalog(engine);
        let corpus = WorktreeNames {
            rooted: &rooted,
            changed: &self.changed,
            removed: &self.removed,
        };
        let probe = fs::domain::LinkTargetProbe::with_fallback_index(
            &reading.root,
            &reading.domain,
            Arc::clone(&reading.fallback_index),
        );
        let exclusion = |target: &str| {
            probe
                .resolution(target)
                .map(|(path, why)| (path, why.word().to_owned()))
        };
        let members: Vec<view::BaseMember> = reading
            .base
            .members
            .iter()
            .map(|m| view::BaseMember {
                path: m.path.clone(),
                bytes: m.bytes.clone(),
            })
            .collect();
        let document = |path: &str, read: &mut dyn FnMut(&model::Document)| {
            if let Some(bytes) = self.pages.get(path) {
                let (_, docs, _) = fs::build_corpus(vec![(path.to_owned(), bytes.clone())]);
                docs.values().for_each(|doc| read(doc));
                return Ok(());
            }
            // An unchanged page: the generation's bytes are the checkout's.
            let absent = || std::io::Error::other(format!("no member {path:?} to project"));
            let lease = engine
                .pin(path)
                .and_then(|lease| lease.ok_or_else(absent))
                .map_err(ViewError::Io)?;
            read(lease.document().map_err(ViewError::Io)?);
            Ok(())
        };
        read.open_worktree_overlay(&WorktreeDelta {
            changed: &self.changed,
            removed: &self.removed,
            names: &self.names,
            document: &document,
            index: &self.index,
            corpus: &corpus,
            mounts: Some(mounts.set()),
            exclusion: &exclusion,
            base: &view::BaseWalk {
                members: &members,
                fold: &reading.base.fold,
            },
            fingerprint: &reading.fingerprint,
        })
        .map_err(|e| store_error("cannot project the worktree", e))
    }
}

/// The generation's rooted names with the checkout's membership.
#[derive(Debug)]
struct WorktreeNames<'a> {
    rooted: &'a model::catalog::RootedCatalog<'a>,
    changed: &'a BTreeSet<String>,
    removed: &'a BTreeSet<String>,
}

impl NameCorpus for WorktreeNames<'_> {
    fn contains(&self, root: Option<&addr::MountName>, path: &str) -> bool {
        match root {
            None => {
                self.changed.contains(path)
                    || (!self.removed.contains(path) && self.rooted.contains(None, path))
            }
            Some(_) => self.rooted.contains(root, path),
        }
    }

    fn root_index(&self, root: &addr::MountName) -> Option<&model::CorpusIndex> {
        self.rooted.root_index(root)
    }
}

#[cfg(test)]
mod tests {
    use super::{Reading, serve_reading};
    use crate::Registry;
    use crate::state::StateStore;
    use wire::ResponseBody;

    /// Another caller moves the workspace, and the store with it, while the
    /// worktree is read. The store stays at that newer generation, and the
    /// answer is still the worktree's, for a page that differs only since then.
    #[test]
    fn a_worktree_read_never_moves_the_store_back() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::write(root.join("a.md"), "# old\n").unwrap();
        }
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# new and longer\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        let query = ["SELECT heading FROM section".to_owned()];
        let answer = serve_reading(&registry, &ws, reading, &query, &|| false, None).unwrap();

        let ResponseBody::SqlWorktree {
            answers, differing, ..
        } = answer
        else {
            panic!("not a sql_worktree body: {answer:?}");
        };
        assert_eq!(differing, 1);
        assert_eq!(answers[0].rows, [[serde_json::json!("old")]]);
        let (_, live) = registry.warm_generation(&ws).unwrap();
        let store = registry.sql_store(&ws).unwrap();
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        assert_eq!(
            read.fingerprint(),
            live.at_fingerprint.0,
            "the store went back"
        );
    }

    /// A statement that hits `DuckDB`'s shared-store memory limit inside
    /// `serve_reading` must refuse as a wire `io_error` rather than returning
    /// `ok: true` with `answers[].error` (which callers read as a rule finding
    /// on the worktree).
    #[test]
    fn a_store_memory_refusal_in_serve_reading_returns_io_error() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::write(root.join("a.md"), "# page\n").unwrap();
        }
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        let query = [
            "SELECT error('failed to allocate data of size 4.0 MiB (26.9 MiB/27.0 MiB used)')"
                .to_owned(),
        ];
        let err = serve_reading(&registry, &ws, reading, &query, &|| false, None)
            .expect_err("memory refusal must not come back as ok:true answers[].error");
        assert_eq!(err.code, wire::ErrorCode::IoError);
        assert!(
            err.cause
                .as_deref()
                .is_some_and(|m| m.contains("ran out of memory")),
            "unexpected cause: {:?}",
            err.cause
        );
    }

    /// Another caller advances the workspace and syncs the store AFTER
    /// `serve_reading` has taken its generation, while it is still waiting to
    /// acquire the store mutex. The store must not revert to the older
    /// generation, and the worktree answer must still match the worktree.
    #[test]
    fn a_concurrent_advance_before_store_lock_never_moves_the_store_back() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = std::sync::Arc::new(Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::write(root.join("a.md"), "# v1\n").unwrap();
        }
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        let store = registry.sql_store(&ws).unwrap();
        let mut guard = store.lock().unwrap();

        let reg_t = std::sync::Arc::clone(&registry);
        let ws_t = ws.clone();
        let handle = std::thread::spawn(move || {
            let query = ["SELECT heading FROM section".to_owned()];
            serve_reading(&reg_t, &ws_t, reading, &query, &|| false, None)
        });

        // Wait until the worker has taken v1's generation and reached the store
        // mutex wait.
        std::thread::sleep(std::time::Duration::from_millis(200));

        // Advance workspace to v2 and sync the store to v2 while the worker is
        // still blocked on the store mutex with v1 in hand.
        std::fs::write(ws.join("a.md"), "# v2 newer generation\n").unwrap();
        let (_, live) = registry.warm_generation(&ws).unwrap();
        let generation: &dyn model::catalog::DocumentCatalog = live.as_ref();
        let corpus = model::catalog::RootedCatalog::ambient(generation);
        guard
            .sync_catalog(
                generation,
                &corpus,
                None,
                None,
                &live.at_fingerprint.0,
                None,
            )
            .unwrap();
        drop(guard);

        let answer = handle.join().unwrap().unwrap();
        let ResponseBody::SqlWorktree {
            answers, differing, ..
        } = answer
        else {
            panic!("not a sql_worktree body: {answer:?}");
        };
        assert_eq!(differing, 1);
        assert_eq!(answers[0].rows, [[serde_json::json!("v1")]]);
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        assert_eq!(
            read.fingerprint(),
            live.at_fingerprint.0,
            "the store went back to v1"
        );
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// Row 6: the out-of-domain link fallback index is populated in
    /// `Reading::take` before `held.read` is opened, resolves dangling bare
    /// names in the worktree (including newly added excluded files), and is
    /// reused without re-walking when a statement spends the overlay.
    #[test]
    fn fallback_index_is_built_before_store_read_and_reused() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::create_dir_all(root.join("meridian")).unwrap();
            std::fs::write(
                root.join("meridian/domain.md"),
                "---\nversion: 2\nignore:\n  - \"ignored/\"\n---\n# Domain\n",
            )
            .unwrap();
            std::fs::write(root.join("a.md"), "# A\n\nSee [[secret-note]].\n").unwrap();
        }
        // Only the worktree has the excluded target file and edits `a.md` so
        // `a.md` is projected through `lay_over`.
        std::fs::write(
            wt.path().join("a.md"),
            "# A edited\n\nSee [[secret-note]].\n",
        )
        .unwrap();
        std::fs::create_dir_all(wt.path().join("ignored")).unwrap();
        std::fs::write(wt.path().join("ignored/secret-note.md"), "# Secret\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        assert_eq!(
            reading.fallback_index.first_for_name("secret-note.md"),
            Some("ignored/secret-note.md"),
            "fallback index must already carry worktree excluded files before store read opens"
        );
        // Remove the excluded file from disk after `Reading::take` so a
        // filesystem walk inside `lay_over` (while `held.read` is open) would
        // miss it — proving `lay_over` uses the prebuilt `fallback_index`.
        std::fs::remove_file(wt.path().join("ignored/secret-note.md")).unwrap();

        let queries =
            ["SELECT exclusion, exclusion_path FROM link WHERE src_path = 'a.md'".to_owned()];
        let answer = serve_reading(&registry, &ws, reading, &queries, &|| false, None).unwrap();
        let ResponseBody::SqlWorktree { answers, .. } = answer else {
            panic!("not a sql_worktree body: {answer:?}");
        };
        assert_eq!(
            answers[0].rows,
            [[
                serde_json::json!("custom-ignore"),
                serde_json::json!("ignored/secret-note.md")
            ]]
        );
    }

    /// Row 7: on a linked git worktree, `Reading::take` hashes only candidate
    /// paths rather than the whole worktree, and produces byte-identical
    /// fingerprint, differing count, doc, link, exclusion, and `.base` answers
    /// to the full-walk fallback across edits, additions, deletions, renames,
    /// dirty held files, gitignored in-domain files, excluded files, and `.base`
    /// changes.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end linked git worktree parity fixture across all mutation axes"
    )]
    fn linked_git_worktree_fast_path_matches_full_walk_and_hashes_only_candidates() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();

        std::fs::create_dir_all(held_dir.join("meridian")).unwrap();
        std::fs::write(
            held_dir.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"ignored/\"\n---\n# Domain\n",
        )
        .unwrap();
        std::fs::write(held_dir.join(".gitignore"), "gitignored-doc.md\n").unwrap();
        std::fs::create_dir_all(held_dir.join("ignored")).unwrap();
        std::fs::write(held_dir.join("ignored/exc1.md"), "# Exc1\n").unwrap();
        std::fs::write(
            held_dir.join("all.base"),
            "views:\n  - type: table\n    name: base1\n",
        )
        .unwrap();
        for i in 0..120 {
            std::fs::write(held_dir.join(format!("p{i}.md")), format!("# Page {i}\n")).unwrap();
        }
        std::fs::write(
            held_dir.join("links.md"),
            "# Links\n\n[[exc1]] [[exc2]] [[p1]]\n",
        )
        .unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        // Mutate the worktree across every axis: edit, add, delete, excluded
        // file add, gitignored-but-in-domain `.md` add, `.base` edit.
        std::fs::write(worktree_dir.join("p1.md"), "# Page 1 edited\n").unwrap();
        std::fs::write(
            worktree_dir.join("added.md"),
            "# Added\n\n[[exc1]] [[exc2]]\n",
        )
        .unwrap();
        std::fs::remove_file(worktree_dir.join("p2.md")).unwrap();
        std::fs::write(
            worktree_dir.join("gitignored-doc.md"),
            "# Gitignored in domain\n",
        )
        .unwrap();
        std::fs::write(worktree_dir.join("ignored/exc2.md"), "# Exc2\n").unwrap();
        std::fs::write(
            worktree_dir.join("all.base"),
            "views:\n  - type: table\n    name: base2\n",
        )
        .unwrap();
        // Also dirty one file in the held checkout (`ws`) to prove `ws` dirty
        // files are detected as differences too.
        std::fs::write(held_dir.join("p3.md"), "# Page 3 dirty in ws\n").unwrap();

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let fast_reading = Reading::take(&registry, &ws, &wt).unwrap();
        assert!(
            fast_reading.hashed_members <= 10,
            "expected fast path to hash only candidates, hashed {}",
            fast_reading.hashed_members
        );
        let full_reading = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert!(
            full_reading.hashed_members >= 120,
            "full walk should hash the whole tree, got {}",
            full_reading.hashed_members
        );
        assert_eq!(
            fast_reading.fingerprint, full_reading.fingerprint,
            "worktree_fingerprint must match full walk byte-for-byte"
        );
        assert_eq!(fast_reading.differing, full_reading.differing);
        assert_eq!(fast_reading.base.fold, full_reading.base.fold);
        assert_eq!(
            fast_reading.fallback_index.first_for_name("exc2.md"),
            full_reading.fallback_index.first_for_name("exc2.md")
        );

        let queries = [
            "SELECT count(*) FROM doc".to_owned(),
            "SELECT path FROM doc WHERE path IN ('p1.md','p2.md','p3.md','added.md','gitignored-doc.md') ORDER BY path".to_owned(),
            "SELECT target_raw, exclusion, exclusion_path FROM link WHERE src_path = 'added.md' ORDER BY target_raw".to_owned(),
            "SELECT name FROM base_view ORDER BY name".to_owned(),
        ];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(
            fast_ans, full_ans,
            "fast path SQL answers must equal full walk"
        );
    }

    std::thread_local! {
        static AFTER_GIT_PROBE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_ENGINE_CAPTURE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn take_after_git_probe_hook() -> Option<Box<dyn FnOnce()>> {
        AFTER_GIT_PROBE_HOOK.with(|cell| cell.borrow_mut().take())
    }

    pub(super) fn take_after_engine_capture_hook() -> Option<Box<dyn FnOnce()>> {
        AFTER_ENGINE_CAPTURE_HOOK.with(|cell| cell.borrow_mut().take())
    }

    /// P1 #1 (`sql_worktree.rs:338`): replacing a tracked hash-domain file in
    /// `ws` with a directory of the same name in `worktree` (e.g. `replace.md`
    /// -> `replace.md/child.md`) must remove the old file leaf from delta so
    /// `worktree_fingerprint`, `differing`, and SQL rows match `take_full`
    /// without a phantom file row or §4.4 collision.
    #[test]
    fn p1_file_replaced_by_dir_in_worktree_matches_full_walk() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();
        std::fs::write(held_dir.join("keep.md"), "# Keep\n").unwrap();
        std::fs::write(held_dir.join("replace.md"), "# Old File\n").unwrap();
        std::fs::create_dir_all(held_dir.join("dir_to_file.md")).unwrap();
        std::fs::write(
            held_dir.join("dir_to_file.md/nested.md"),
            "# Nested In Dir\n",
        )
        .unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        // Replace file `replace.md` with directory `replace.md/child.md` in `wt`,
        // and replace directory `dir_to_file.md/` with file `dir_to_file.md`.
        std::fs::remove_file(worktree_dir.join("replace.md")).unwrap();
        std::fs::create_dir_all(worktree_dir.join("replace.md")).unwrap();
        std::fs::write(worktree_dir.join("replace.md/child.md"), "# Child\n").unwrap();
        std::fs::remove_dir_all(worktree_dir.join("dir_to_file.md")).unwrap();
        std::fs::write(worktree_dir.join("dir_to_file.md"), "# Now A File\n").unwrap();

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let fast_reading = Reading::take(&registry, &ws, &wt).unwrap();
        let full_reading = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert_eq!(
            fast_reading.fingerprint, full_reading.fingerprint,
            "file->dir replacement fingerprint must match full walk"
        );
        assert_eq!(
            fast_reading.differing, full_reading.differing,
            "file->dir replacement differing count must match full walk"
        );

        let queries = ["SELECT path FROM doc ORDER BY path".to_owned()];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(
            fast_ans, full_ans,
            "file->dir replacement SQL rows must match full walk without phantom doc"
        );
    }

    /// P1 #2 (`sql_worktree.rs:302`): if `worktree`'s HEAD advances between
    /// `GitWorktreeContext::probe` and `git_status_paths(worktree)`,
    /// `take_git_worktree` must detect the moved `worktree` HEAD and fall back
    /// to `take_full` instead of serving `ws`'s stale docs and fingerprint.
    #[test]
    fn p1_worktree_head_advance_during_git_probe_falls_back_to_full_walk() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();
        std::fs::write(held_dir.join("a.md"), "# v1\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "c1"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let wt_for_hook = wt.clone();
        AFTER_GIT_PROBE_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::fs::write(wt_for_hook.join("a.md"), "# v2 committed mid-probe\n").unwrap();
                git_in(&wt_for_hook, &["add", "a.md"]);
                git_in(&wt_for_hook, &["commit", "-q", "-m", "c2"]);
            }));
        });

        let reading = Reading::take(&registry, &ws, &wt).unwrap();
        let full = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert_eq!(
            reading.fingerprint, full.fingerprint,
            "moved worktree HEAD must fall back to full walk"
        );
        assert_eq!(reading.differing, 1);

        let queries = ["SELECT heading FROM section WHERE path = 'a.md'".to_owned()];
        let ans = serve_reading(&registry, &ws, reading, &queries, &|| false, None).unwrap();
        let ResponseBody::SqlWorktree { answers, .. } = ans else {
            panic!("not a sql_worktree body: {ans:?}");
        };
        assert_eq!(
            answers[0].rows,
            [[serde_json::json!("v2 committed mid-probe")]]
        );
    }

    /// P1 #3 (`sql_worktree.rs:735`): for a subdirectory workspace with a
    /// non-empty repo prefix, `git status` collapses an untracked or ignored
    /// directory equal to (`vault/`) or enclosing (`a/` for `a/vault/`) the
    /// workspace prefix. `git_status_paths` must fall back to `take_full`
    /// rather than dropping the entry and missing worktree files.
    #[test]
    fn p1_subdir_workspace_enclosing_or_equal_untracked_ignored_dir_falls_back() {
        for (label, gitignore, subdir) in [
            ("enclosing_ignored", Some("a/\n"), "a/vault"),
            ("equal_untracked", None, "vault"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let cache = home.path().join("cache");
            std::fs::create_dir_all(&cache).unwrap();
            let registry = Registry::new(
                StateStore::new(home.path().join("state.json")),
                cache,
                Vec::new(),
            );
            let root_tmp = tempfile::tempdir().unwrap();
            let held_repo = root_tmp.path().join("repo");
            let wt_repo = root_tmp.path().join("wt_repo");
            std::fs::create_dir_all(&held_repo).unwrap();
            std::fs::write(held_repo.join("README.md"), "# Repo\n").unwrap();
            if let Some(ig) = gitignore {
                std::fs::write(held_repo.join(".gitignore"), ig).unwrap();
            }

            git_in(&held_repo, &["init", "-q", "-b", "main"]);
            git_in(&held_repo, &["add", "."]);
            git_in(&held_repo, &["commit", "-q", "-m", "init"]);
            git_in(
                &held_repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "wt-branch",
                    wt_repo.to_str().unwrap(),
                    "HEAD",
                ],
            );

            let held_ws = held_repo.join(subdir);
            let wt_ws = wt_repo.join(subdir);
            std::fs::create_dir_all(&held_ws).unwrap();
            std::fs::create_dir_all(&wt_ws).unwrap();
            std::fs::write(held_ws.join("doc1.md"), "# Doc 1\n").unwrap();
            std::fs::write(wt_ws.join("doc1.md"), "# Doc 1\n").unwrap();
            std::fs::write(wt_ws.join("only_wt.md"), "# Only WT\n").unwrap();

            let ws = workspace::canonicalize(&held_ws).unwrap();
            let wt = workspace::canonicalize(&wt_ws).unwrap();
            crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

            let reading = Reading::take(&registry, &ws, &wt).unwrap();
            let full = Reading::take_full(&registry, &ws, &wt).unwrap();
            assert_eq!(
                reading.fingerprint, full.fingerprint,
                "{label}: fingerprint must match full walk"
            );
            assert_eq!(
                reading.differing, full.differing,
                "{label}: differing count must match full walk"
            );

            let queries = ["SELECT path FROM doc ORDER BY path".to_owned()];
            let fast_ans =
                serve_reading(&registry, &ws, reading, &queries, &|| false, None).unwrap();
            let full_ans = serve_reading(&registry, &ws, full, &queries, &|| false, None).unwrap();
            assert_eq!(fast_ans, full_ans, "{label}: SQL rows must match full walk");
        }
    }

    /// P2 #2 (`sql_worktree.rs:268`): with a live feed registered on `ws`,
    /// `take_git_worktree` exercises the cached `.base` and `FallbackIndex`
    /// plane-patching branches and matches `take_full`.
    #[test]
    fn p2_live_feed_exercises_plane_patching_and_matches_full_walk() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();
        std::fs::create_dir_all(held_dir.join("meridian")).unwrap();
        std::fs::write(
            held_dir.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"ignored/\"\n---\n# Domain\n",
        )
        .unwrap();
        std::fs::create_dir_all(held_dir.join("ignored")).unwrap();
        std::fs::write(held_dir.join("ignored/exc1.md"), "# Exc1\n").unwrap();
        std::fs::write(
            held_dir.join("all.base"),
            "views:\n  - type: table\n    name: base1\n",
        )
        .unwrap();
        std::fs::write(held_dir.join("a.md"), "# A\n\n[[exc1]] [[exc2]]\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        std::fs::write(
            worktree_dir.join("a.md"),
            "# A edited\n\n[[exc1]] [[exc2]]\n",
        )
        .unwrap();
        std::fs::write(worktree_dir.join("ignored/exc2.md"), "# Exc2\n").unwrap();
        std::fs::write(
            worktree_dir.join("all.base"),
            "views:\n  - type: table\n    name: base2\n",
        )
        .unwrap();

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        // Register `ws` so `enter_cold` starts a live feed and `cookie_barrier`
        // returns `CookieOutcome::Seen`, warming both cached planes on `ws`.
        let _ = registry.register(&ws);
        std::thread::sleep(std::time::Duration::from_millis(100));
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let fast_reading = Reading::take(&registry, &ws, &wt).unwrap();
        assert!(
            fast_reading.patched_base && fast_reading.patched_fallback,
            "live feed must exercise both plane-patching branches (base={}, fallback={})",
            fast_reading.patched_base,
            fast_reading.patched_fallback
        );
        let full_reading = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert_eq!(fast_reading.fingerprint, full_reading.fingerprint);
        assert_eq!(fast_reading.base.fold, full_reading.base.fold);
        assert_eq!(
            fast_reading.fallback_index.first_for_name("exc2.md"),
            full_reading.fallback_index.first_for_name("exc2.md")
        );

        let queries = [
            "SELECT target_raw, exclusion, exclusion_path FROM link WHERE src_path = 'a.md' ORDER BY target_raw".to_owned(),
            "SELECT name FROM base_view ORDER BY name".to_owned(),
        ];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(fast_ans, full_ans);
    }

    /// P2 #3 (`view/store.rs:2800`): after `close_idle_sql_stores` closes a
    /// store that synced generation N+1, reopening it for a late caller holding
    /// generation N must not roll the on-disk store back to N.
    #[test]
    fn p2_idle_close_reopen_never_rolls_store_back() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let held = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(held.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();
        let (_, engine_v1) = registry.warm_generation(&ws).unwrap();

        // Advance to v2 and sync the SQL store to v2.
        std::fs::write(ws.join("a.md"), "# v2 newer\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        let (_, engine_v2) = registry.warm_generation(&ws).unwrap();
        assert!(engine_v2.generation_seq() > engine_v1.generation_seq());

        // Idle-close the store so the next open starts with a fresh SqlStore.
        let closed = registry.close_idle_sql_stores();
        assert!(closed >= 1, "expected idle sql store to close");

        // A late caller attempting to sync v1 onto the reopened store must be
        // rejected as superseded and must leave the store pinned at v2.
        let err = crate::sql_op::sync_and_open_read_for_middleware(&registry, &ws, &engine_v1);
        assert!(
            err.is_err(),
            "reopened store must reject rollback to older generation v1"
        );
        let store = registry.sql_store(&ws).unwrap();
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        assert_eq!(
            read.fingerprint(),
            engine_v2.at_fingerprint.0,
            "reopened store must remain at v2"
        );
    }

    /// R2 P1 (`sql_worktree.rs:385`): when `ws` has an untracked directory
    /// member recorded in `base_engine.leaves` and absent from `worktree`,
    /// deleting that directory in `ws` between `after_engine` capture and
    /// `candidate_dirs` expansion must still emit `(rel, None)` in `delta`
    /// because expansion enumerates `base_engine.leaves` instead of walking
    /// live `held_root` on disk.
    #[test]
    fn p1_deleted_ws_untracked_dir_after_engine_capture_matches_full_walk() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();
        std::fs::write(held_dir.join("keep.md"), "# Keep\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        // Create an untracked directory with a markdown leaf in `ws` only.
        std::fs::create_dir_all(held_dir.join("drafts")).unwrap();
        std::fs::write(held_dir.join("drafts/note.md"), "# Ephemeral Draft\n").unwrap();

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        // Simulate another agent deleting `ws/drafts` right after `after_engine`
        // was captured and before `candidate_dirs` expansion runs.
        let ws_for_hook = ws.clone();
        AFTER_ENGINE_CAPTURE_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_dir_all(ws_for_hook.join("drafts")).unwrap();
            }));
        });

        let fast_reading = Reading::take(&registry, &ws, &wt).unwrap();
        let full_reading = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert_eq!(
            fast_reading.fingerprint, full_reading.fingerprint,
            "worktree fingerprint must not retain phantom deleted ws untracked member"
        );

        let queries = ["SELECT path FROM doc ORDER BY path".to_owned()];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(
            fast_ans, full_ans,
            "SQL rows must match full walk without phantom doc or IoError"
        );
    }

    /// R2 P2 (`registry.rs:6828`): `Registry::prewarm_sql` must record
    /// `synced_seq` on both the live `SqlStore` and `Registry::sql_synced_seqs`
    /// so a late caller holding an older generation (with
    /// `retry_if_resident_newer = false`) cannot roll the store back.
    #[test]
    fn p2_prewarm_sql_records_synced_seq_blocking_late_rollback() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(root_tmp.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        // Warm v2 without syncing it to SqlStore (simulates a late caller).
        std::fs::write(ws.join("a.md"), "# v2 stale\n").unwrap();
        let (_, engine_v2) = registry.warm_generation(&ws).unwrap();

        // Advance workspace to v3 and append via `prewarm_sql`.
        std::fs::write(ws.join("a.md"), "# v3 prewarmed\n").unwrap();
        let (_, engine_v3) = registry.warm_generation(&ws).unwrap();
        registry.prewarm_sql(&ws, &engine_v3);

        let store = registry.sql_store(&ws).unwrap();
        assert_eq!(
            store.lock().unwrap().synced_seq(),
            engine_v3.generation_seq(),
            "prewarm_sql must advance SqlStore::synced_seq"
        );

        // Late caller holding v2 with `retry_if_resident_newer = false` must
        // be rejected as superseded and must not roll the store back from v3.
        let Err(err) = crate::sql_op::sync_and_open_read_for_middleware(&registry, &ws, &engine_v2)
        else {
            panic!("late v2 caller must be rejected as superseded after prewarm_sql");
        };
        assert_eq!(
            err.code,
            wire::ErrorCode::WorkspaceBusy,
            "expected WorkspaceBusy superseded rejection, got: {err:?}"
        );
        assert!(
            err.message
                .as_deref()
                .is_some_and(|m| m.contains("generation advanced")),
            "expected superseded rejection message, got: {err:?}"
        );
        assert_eq!(
            store.lock().unwrap().pin().unwrap().unwrap().fingerprint,
            engine_v3.at_fingerprint.0,
            "store pin must remain at v3 after late v2 caller"
        );
    }

    /// R2 P2 (`sql_worktree.rs:382`): an unreadable directory inside a
    /// worktree candidate directory must return `IoError` rather than being
    /// silently skipped with missing SQL rows.
    #[cfg(unix)]
    #[test]
    fn p2_worktree_unreadable_candidate_dir_returns_io_error() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(&held_dir).unwrap();
        std::fs::write(held_dir.join("keep.md"), "# Keep\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        let locked = worktree_dir.join("untracked/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(worktree_dir.join("untracked/visible.md"), "# Visible\n").unwrap();
        std::fs::write(locked.join("secret.md"), "# Secret\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Skip if running as root where mode 0000 is still readable.
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let res = Reading::take(&registry, &ws, &wt);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        let Err(err) = res else {
            panic!("unreadable worktree candidate dir must fail closed");
        };
        assert_eq!(
            err.code,
            wire::ErrorCode::IoError,
            "expected IoError for unreadable worktree candidate dir, got {err:?}"
        );
    }

    /// PR #659 R1 P1 (`sql_worktree.rs:400-404`): dot-segment directories
    /// (e.g. `.cache/locked` mode 0000) and subdirs under a `mdfs_config.yaml`-
    /// pruned ancestor (e.g. `ignored_dir/sub/locked` mode 0000) are outside
    /// the hash domain and must be skipped without walking or returning
    /// `IoError`.
    #[cfg(unix)]
    #[test]
    fn p1_worktree_dot_segment_and_pruned_ancestor_candidate_dirs_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        std::fs::create_dir_all(held_dir.join("ignored_dir")).unwrap();
        std::fs::write(
            held_dir.join("mdfs_config.yaml"),
            "version: 1\nignore:\n  - \"ignored_dir/\"\n",
        )
        .unwrap();
        std::fs::write(held_dir.join("ignored_dir/tracked.txt"), "x\n").unwrap();
        std::fs::write(held_dir.join("keep.md"), "# Keep\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        // Dot-segment dir with a readable sibling so `git status` reports `.cache/`,
        // plus an unreadable subdir `.cache/locked`.
        let dot_locked = worktree_dir.join(".cache/locked");
        std::fs::create_dir_all(&dot_locked).unwrap();
        std::fs::write(worktree_dir.join(".cache/visible.md"), "# Dot\n").unwrap();
        std::fs::write(dot_locked.join("x.md"), "# Dot Locked\n").unwrap();

        // Pruned-ancestor subdir `ignored_dir/sub/` reported by `git status`
        // (because `ignored_dir/tracked.txt` is tracked), holding a readable
        // sibling plus an unreadable subdir `ignored_dir/sub/locked`.
        let ignored_locked = worktree_dir.join("ignored_dir/sub/locked");
        std::fs::create_dir_all(&ignored_locked).unwrap();
        std::fs::write(worktree_dir.join("ignored_dir/sub/visible.md"), "# Ign\n").unwrap();
        std::fs::write(ignored_locked.join("y.md"), "# Ign Locked\n").unwrap();

        std::fs::set_permissions(&dot_locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&ignored_locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        if std::fs::read_dir(&dot_locked).is_ok() {
            std::fs::set_permissions(&dot_locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&ignored_locked, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            return;
        }

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let fast_res = Reading::take(&registry, &ws, &wt);
        let full_res = Reading::take_full(&registry, &ws, &wt);
        std::fs::set_permissions(&dot_locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&ignored_locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fast_reading =
            fast_res.expect("dot-segment and pruned-ancestor dirs must not fail closed");
        let full_reading = full_res.expect("full walk skips dot-segment and pruned-ancestor dirs");
        assert_eq!(fast_reading.fingerprint, full_reading.fingerprint);
        let queries = ["SELECT path FROM doc ORDER BY path".to_owned()];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(fast_ans, full_ans);
    }

    /// PR #659 R1 P1 (`sql_worktree.rs:400-404`): nested `candidate_dirs`
    /// (`a/b`, `c/d`, `e/f` from `held_status.dirs`) whose ancestor in
    /// `worktree` became a regular file (`ENOTDIR`), a symlink loop (`ELOOP`),
    /// or a symlink to an outside directory must be skipped without `IoError`
    /// or symlink escape, matching `take_full`.
    #[cfg(unix)]
    #[test]
    fn p1_worktree_nested_dir_with_file_or_symlink_ancestor_matches_full_walk() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let root_tmp = tempfile::tempdir().unwrap();
        let held_dir = root_tmp.path().join("ws");
        let worktree_dir = root_tmp.path().join("wt");
        let outside_dir = root_tmp.path().join("outside");
        std::fs::create_dir_all(outside_dir.join("f")).unwrap();
        std::fs::write(outside_dir.join("f/escape.md"), "# Escape\n").unwrap();

        for p in ["a", "c", "e"] {
            std::fs::create_dir_all(held_dir.join(p)).unwrap();
            std::fs::write(held_dir.join(p).join("tracked.txt"), "x\n").unwrap();
        }
        std::fs::write(held_dir.join("keep.md"), "# Keep\n").unwrap();

        git_in(&held_dir, &["init", "-q", "-b", "main"]);
        git_in(&held_dir, &["add", "."]);
        git_in(&held_dir, &["commit", "-q", "-m", "init"]);
        git_in(
            &held_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                worktree_dir.to_str().unwrap(),
                "HEAD",
            ],
        );

        // Untracked nested dirs in `held` populate `held_status.dirs` with `a/b`, `c/d`, `e/f`.
        for (p, sub) in [("a", "b"), ("c", "d"), ("e", "f")] {
            let d = held_dir.join(p).join(sub);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("note.md"), "# Held\n").unwrap();
        }

        // In `worktree`: `a` becomes a regular file, `c` becomes a symlink loop,
        // `e` becomes a symlink pointing outside the worktree.
        std::fs::remove_dir_all(worktree_dir.join("a")).unwrap();
        std::fs::write(worktree_dir.join("a"), "not a dir\n").unwrap();

        std::fs::remove_dir_all(worktree_dir.join("c")).unwrap();
        symlink("c", worktree_dir.join("c")).unwrap();

        std::fs::remove_dir_all(worktree_dir.join("e")).unwrap();
        symlink(&outside_dir, worktree_dir.join("e")).unwrap();

        let ws = workspace::canonicalize(&held_dir).unwrap();
        let wt = workspace::canonicalize(&worktree_dir).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let fast_reading = Reading::take(&registry, &ws, &wt)
            .expect("file/symlink ancestor in worktree must not fail with ENOTDIR/ELOOP");
        let full_reading = Reading::take_full(&registry, &ws, &wt).unwrap();
        assert_eq!(
            fast_reading.fingerprint, full_reading.fingerprint,
            "symlink escape must not inject outside files and file/loop ancestors must match full walk"
        );
        let queries = ["SELECT path FROM doc ORDER BY path".to_owned()];
        let fast_ans =
            serve_reading(&registry, &ws, fast_reading, &queries, &|| false, None).unwrap();
        let full_ans =
            serve_reading(&registry, &ws, full_reading, &queries, &|| false, None).unwrap();
        assert_eq!(
            fast_ans, full_ans,
            "SQL rows with file/symlink ancestors must match full walk"
        );
    }
}
