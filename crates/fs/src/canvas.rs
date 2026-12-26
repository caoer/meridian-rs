//! The `.canvas` carrier walk (`move.md` §4 class 5) — the hash domain's rules
//! with the floor swapped from `*.md` to `*.canvas`.
//!
//! A JSON Canvas is never a corpus member: its bytes do not hash, it holds no
//! headings and answers no read. It is a *carrier* — it names pages by path —
//! and the move door rewrites those names, so the door must find canvases
//! exactly where a hashed page would be found and nowhere else.
//!
//! This crate stays JSON-free (its charter): it hands raw bytes up, and `query`
//! parses them beside its only consumer.

use std::io;
use std::path::PathBuf;

use crate::domain::Domain;
use crate::{DomainCache, DomainFiles, Listings, WorkspaceRoot};

/// Every `.canvas` file of the workspace as `(workspace-relative path, raw
/// bytes)`, path byte order — the shape the move door's planner consumes.
///
/// A canvas the walk found but cannot read is an ERROR, not an absence: the
/// door is about to rewrite references, and a carrier it could not read is one
/// it cannot promise anything about. This is the same posture
/// [`crate::hash_domain`]'s reader takes for a domain file.
///
/// # Errors
/// I/O failure loading the domain config, or reading a canvas the walk found.
pub fn canvas_files(root: &WorkspaceRoot) -> io::Result<DomainFiles> {
    let domain = Domain::load(root)?;
    canvas_files_under(root, &domain)
}

/// [`canvas_files`] against an already-loaded domain.
///
/// # Errors
/// As [`canvas_files`].
pub fn canvas_files_under(root: &WorkspaceRoot, domain: &Domain) -> io::Result<DomainFiles> {
    canvas_files_from(root, domain, &Listings::none())
}

/// [`canvas_files_under`], listing only the directories that moved since
/// `kept`. Every canvas is read either way.
///
/// # Errors
/// As [`canvas_files`].
pub fn canvas_files_from(
    root: &WorkspaceRoot,
    domain: &Domain,
    kept: &Listings,
) -> io::Result<DomainFiles> {
    read_all(
        root,
        crate::walk_extension(root, domain, "canvas", kept)?.rels,
    )
}

/// The canvases of the tree as `cache` last observed it, each read now: no
/// walk and no `stat` beyond that observation's own.
///
/// # Errors
/// I/O failure reading a canvas the observation listed.
pub fn canvas_files_at(root: &WorkspaceRoot, cache: &DomainCache) -> io::Result<DomainFiles> {
    read_all(root, cache.listed_extension("canvas"))
}

/// A canvas gone since it was listed (or replaced by a symlink/non-regular file)
/// is one that left: it carries nothing. Uses [`crate::read_member_nofollow`] so
/// a symlink or FIFO swapped in after listing is never followed or blocked on.
fn read_all(root: &WorkspaceRoot, rels: Vec<PathBuf>) -> io::Result<DomainFiles> {
    let mut out = DomainFiles::with_capacity(rels.len());
    for rel in rels {
        crate::caller::check()?;
        let Some(path) = rel.to_str() else { continue };
        match crate::read_member_nofollow(&root.0, &rel) {
            Ok(Some(bytes)) => out.push((path.to_owned(), bytes)),
            Ok(None) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}
