//! The `.base` membership walk (`base-projection.md` §3) — the hash domain's
//! rules with the floor swapped from `*.md` to `*.base`.
//!
//! It lives here, beside [`crate::domain_snapshot`], because membership is a
//! DIRECTORY-ENUMERATION question: paths are on-disk spellings by construction,
//! a directory that cannot be enumerated reads as absence, and a member whose
//! bytes cannot be read is NOT absence — the walk saw it, so it comes back with
//! its error attached (§4.4).
//!
//! This crate stays YAML-free (its charter): it hands raw bytes up, and `view`
//! parses them beside its only consumer.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::domain::{self, Domain, PathVerifyCache, VerifiedFile};
use crate::{Listings, WorkspaceRoot};

/// One `.base` member as the walk found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseMember {
    /// Workspace-relative ON-DISK spelling (§3 — never a caller's spelling).
    pub path: String,
    /// The member's raw bytes, or the message of whatever refused to read them
    /// (§4.4: a member the walk saw but could not read is a NAMED row, never
    /// an absence).
    pub bytes: Result<Vec<u8>, String>,
}

/// A `.base` walk's whole finding: the members and the `bf:` witness folded
/// over them (`base-projection.md` §6.2).
#[derive(Debug, Clone)]
pub struct BaseSnapshot {
    /// Members in path byte order — the order the fold used.
    pub members: Vec<BaseMember>,
    /// `bf:` + hex ([`model::base_fold`]).
    pub fold: String,
    /// Every directory listed and every member read. A walk that is not
    /// complete answers its own call and is never kept for a later one
    /// (`base-projection.md` §7): its gaps may be transient.
    pub complete: bool,
}

/// Walk `root` for `.base` members and fold the §6.2 witness over them.
///
/// Membership (§3): final extension exactly `.base`, **case-exact** against the
/// name read from the directory, under the SAME ignore rules the hash domain
/// applies — the dot-segment floor and `meridian/domain.md`'s custom list. So
/// membership moves when the domain config moves, and there is no second rule
/// surface to maintain.
///
/// This is a distinct walk from [`crate::domain::LinkTargetProbe`]'s fallback
/// index, which deliberately does NOT prune custom-ignored directories
/// (excluded files are exactly what that index exists to find).
///
/// # Errors
/// I/O failure loading the domain config. A per-entry read failure is NOT an
/// error: it rides its member as [`BaseMember::bytes`]`::Err`. A directory that
/// cannot be enumerated reads as absence (its paths are unknowable — the
/// standing posture).
pub fn base_snapshot(root: &WorkspaceRoot) -> io::Result<BaseSnapshot> {
    let domain = Domain::load(root)?;
    base_snapshot_under(root, &domain)
}

/// [`base_snapshot`] against an already-loaded domain — the shape a caller who
/// holds the domain (every sql lane does) uses to avoid a second config read.
///
/// # Errors
/// As [`base_snapshot`].
pub fn base_snapshot_under(root: &WorkspaceRoot, domain: &Domain) -> io::Result<BaseSnapshot> {
    base_snapshot_from(root, domain, &Listings::none()).map(|(walk, _)| walk)
}

/// [`base_snapshot_under`], listing only the directories that moved since
/// `kept` (§7). Every member is read either way. Also answers how many
/// directories it listed.
///
/// # Errors
/// As [`base_snapshot`].
pub fn base_snapshot_from(
    root: &WorkspaceRoot,
    domain: &Domain,
    kept: &Listings,
) -> io::Result<(BaseSnapshot, u64)> {
    let span = timing::op::phase("base.snapshot");
    let found = crate::walk_extension(root, domain, "base", kept)?;
    let mut members: Vec<BaseMember> = Vec::with_capacity(found.rels.len());
    for rel in &found.rels {
        crate::caller::check()?;
        let Some(path) = rel.to_str() else {
            continue;
        };
        let bytes = std::fs::read(root.0.join(rel)).map_err(|e| e.to_string());
        members.push(BaseMember {
            path: path.to_owned(),
            bytes,
        });
    }
    // The walk sorts by path component; members are searched by string.
    members.sort_unstable_by(|a, b| a.path.cmp(&b.path));

    let fold = fold_members(&members);
    let complete = found.complete && members.iter().all(|m| m.bytes.is_ok());
    span.stop();
    let snapshot = BaseSnapshot {
        members,
        fold,
        complete,
    };
    Ok((snapshot, found.enumerated))
}

/// Incrementally update a complete [`BaseSnapshot`] from a feed's dirty `.base`
/// paths and removed path prefixes (`base-projection.md` §7), under `domain`.
///
/// Returns `None` when every probed path matches `prev` and every probe
/// completed cleanly, so the caller can keep the existing `Arc<BaseSnapshot>`
/// without cloning members or recomputing `base_fold`. Returns `Some(updated)`
/// when any member appeared, changed, vanished, or could not be probed/read
/// (`updated.complete == false`).
#[must_use]
pub fn patch_base_snapshot(
    root: &WorkspaceRoot,
    domain: &Domain,
    prev: &BaseSnapshot,
    dirty: &BTreeSet<PathBuf>,
    removed_prefixes: &BTreeSet<PathBuf>,
) -> Option<BaseSnapshot> {
    let mut to_check: BTreeSet<String> = BTreeSet::new();
    for rel in dirty {
        if let Some(s) = normalized_rel(rel) {
            to_check.insert(s);
        }
    }
    if !removed_prefixes.is_empty() {
        let prefixes: Vec<String> = removed_prefixes
            .iter()
            .filter_map(|p| normalized_rel(p))
            .collect();
        if !prefixes.is_empty() {
            for member in &prev.members {
                if prefixes
                    .iter()
                    .any(|pref| matches_prefix(&member.path, pref))
                {
                    to_check.insert(member.path.clone());
                }
            }
        }
    }
    if to_check.is_empty() {
        return None;
    }

    let mut path_cache = PathVerifyCache::default();
    let mut complete = prev.complete;
    let mut updates: BTreeMap<String, Option<BaseMember>> = BTreeMap::new();

    for path_str in to_check {
        let (probed, entry_complete) = probe_base_member(root, domain, &path_str, &mut path_cache);
        complete &= entry_complete;
        let existing = prev
            .members
            .binary_search_by(|m| m.path.as_str().cmp(path_str.as_str()))
            .ok()
            .map(|idx| &prev.members[idx]);
        if probed.as_ref() != existing {
            updates.insert(path_str, probed);
        }
    }

    if updates.is_empty() && complete {
        return None;
    }

    let mut by_path: BTreeMap<String, BaseMember> = prev
        .members
        .iter()
        .cloned()
        .map(|m| (m.path.clone(), m))
        .collect();
    for (path, member) in updates {
        match member {
            Some(m) => {
                by_path.insert(path, m);
            }
            None => {
                by_path.remove(&path);
            }
        }
    }
    let members: Vec<BaseMember> = by_path.into_values().collect();
    let fold = fold_members(&members);
    let complete = complete && members.iter().all(|m| m.bytes.is_ok());
    Some(BaseSnapshot {
        members,
        fold,
        complete,
    })
}

fn fold_members(members: &[BaseMember]) -> String {
    let leaves: Vec<model::BaseMemberLeaf<'_>> = members
        .iter()
        .map(|m| model::BaseMemberLeaf {
            path: &m.path,
            leaf: m.bytes.as_ref().ok().map(|b| model::leaf_digest(b)),
        })
        .collect();
    model::base_fold(&leaves)
}

fn normalized_rel(rel: &Path) -> Option<String> {
    let mut out = String::new();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        let seg = seg.to_str()?;
        if domain::dot_segment(seg) {
            return None;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(seg);
    }
    (!out.is_empty()).then_some(out)
}

fn matches_prefix(path: &str, prefix: &str) -> bool {
    path == prefix || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Whether a regular file at `rel` is a `.base` member under `domain`.
#[must_use]
pub fn is_member_path(domain: &Domain, rel: &Path) -> bool {
    rel.extension().is_some_and(|e| e == "base") && crate::in_extension_domain(domain, rel)
}

/// Every `.base` member at or under `rel` under `domain` (dot-segments and
/// `domain.prunes_dir` skipped, matching [`base_snapshot_under`]). Used to
/// expand a changed directory when patching a [`BaseSnapshot`] for another
/// checkout.
#[must_use]
pub fn base_files_under(root: &WorkspaceRoot, domain: &Domain, rel: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(rel_str) = normalized_rel(rel) else {
        return out;
    };
    let rel_clean = PathBuf::from(rel_str);
    let abs = root.0.join(&rel_clean);
    let Ok(meta) = std::fs::symlink_metadata(&abs) else {
        return out;
    };
    if meta.file_type().is_file() {
        if is_member_path(domain, &rel_clean) {
            out.push(rel_clean);
        }
        return out;
    }
    if !meta.file_type().is_dir() || domain.prunes_dir(&rel_clean) {
        return out;
    }
    let mut stack = vec![(abs, rel_clean)];
    while let Some((dir_abs, dir_rel)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir_abs) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if domain::dot_segment(&name) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let child_rel = dir_rel.join(&name);
            if ft.is_dir() {
                if !domain.prunes_dir(&child_rel) {
                    stack.push((entry.path(), child_rel));
                }
            } else if ft.is_file() && is_member_path(domain, &child_rel) {
                out.push(child_rel);
            }
        }
    }
    out
}

fn probe_base_member(
    root: &WorkspaceRoot,
    domain: &Domain,
    path_str: &str,
    path_cache: &mut PathVerifyCache,
) -> (Option<BaseMember>, bool) {
    let rel = Path::new(path_str);
    if !is_member_path(domain, rel) {
        return (None, true);
    }
    match domain::verify_regular_file(root, rel, path_cache) {
        VerifiedFile::Present => {}
        VerifiedFile::Absent => return (None, true),
        VerifiedFile::Unreadable => return (None, false),
    }
    let abs = root.0.join(rel);
    match std::fs::read(&abs) {
        Ok(bytes) => (
            Some(BaseMember {
                path: path_str.to_owned(),
                bytes: Ok(bytes),
            }),
            true,
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (None, true),
        Err(e) => (
            Some(BaseMember {
                path: path_str.to_owned(),
                bytes: Err(e.to_string()),
            }),
            false,
        ),
    }
}

// Membership itself — the case-exact extension match and the two rules that
// survive the swapped floor — is [`crate::walk_extension`], shared with the
// `.canvas` carrier walk so one edit moves both.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_snapshot_from_aborts_on_caller_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        for i in 0..8 {
            let sub = ws.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("view.base"), "views: []\n").unwrap();
        }
        let root = WorkspaceRoot(ws);
        let domain = Domain::load(&root).unwrap();

        let _watch = crate::caller::watch(|| Some(crate::caller::Gone::Stopping));
        let err = base_snapshot_from(&root, &domain, &Listings::none())
            .expect_err("cancelled base_snapshot_from must abort instead of returning partial/ok");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }
}
