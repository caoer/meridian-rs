//! Disk truth in, atomic splices out: read/walk/watch feeding the model; tmp+fsync+rename
//! splice execution.
//!
//! # Charter
//! **Owns:** the disk boundary. Reading workspace files (refusing non-UTF-8 — spans must
//! denote exact disk bytes or splice corrupts files), walking the corpus, watching for
//! changes, and *executing* validated splices atomically (tmp + fsync + rename).
//! Feeds `model` and nothing else.
//!
//! **Never does:** writing bytes it didn't splice, caching anything to disk (law 2: no
//! snapshot files, no second database), interpreting content.
//!
//! # Law enforcement
//! Write execution demands `model::ValidatedBatch` — a token only `model`'s CAS
//! validation can mint. An unvalidated write cannot reach disk by construction; the
//! splice pipeline (validate in `model`, execute here) is enforced by types, not review.

// The daemon runs this code: `eprintln!` panics the thread on a failed write
// (full disk, closed pipe); `timing::say!` drops the line (docs/laws.md, `timing`).
#![warn(clippy::print_stderr, clippy::print_stdout)]

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};

pub mod base;
#[cfg(target_os = "macos")]
mod bulkstat;
pub mod caller;
pub mod canvas;
pub mod checkpoint;
mod cow_map;
pub mod digestmemo;
pub mod domain;
pub mod fence;
pub mod forest;
pub mod guard;
pub mod hydration;
pub mod intent;
mod listing;
pub mod radix;
pub mod resident;
pub mod stable;

#[cfg(test)]
use listing::DirSeen;
use listing::{DirEntryKind, DirMemo};
pub use listing::{IgnoredListings, Listings};

/// The workspace root every wire `path` resolves strictly inside. Constructed
/// once at process start; path-escape rejection (`bad_path`) anchors here.
#[derive(Debug, Clone)]
pub struct WorkspaceRoot(pub PathBuf);

/// Read a regular file without ever waiting on a FIFO, socket, or device.
///
/// Follows symlinks (matching [`std::fs::read`]), so a symlink to a regular
/// file is read normally, while a pipe (FIFO), socket, or device — whether
/// named directly or reached through a symlink — is refused immediately with
/// `ENXIO` instead of blocking in `open(2)`. Directories return `EISDIR`
/// (matching [`std::fs::read`]).
///
/// # Errors
/// I/O failure opening or reading the file, `EISDIR` on a directory, or
/// `ENXIO` on any non-regular file (FIFO, socket, device).
#[cfg(unix)]
pub fn read_regular_nonblock(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        // macOS/BSD return EOPNOTSUPP on open(2) of a Unix domain socket where
        // Linux returns ENXIO; normalize so both platforms report ENXIO.
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
            return Err(io::Error::from_raw_os_error(libc::ENXIO));
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    let kind = meta.file_type();
    if kind.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !kind.is_file() {
        return Err(io::Error::from_raw_os_error(libc::ENXIO));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len().saturating_add(1)).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Off unix there is no `O_NONBLOCK` FIFO open; read the path directly.
///
/// # Errors
/// I/O failure opening or reading the file.
#[cfg(not(unix))]
pub fn read_regular_nonblock(path: &Path) -> io::Result<Vec<u8>> {
    fs::read(path)
}

/// Read a UTF-8 regular file without ever waiting on a FIFO, socket, or device.
///
/// # Errors
/// As [`read_regular_nonblock`], plus `ErrorKind::InvalidData` when the file is
/// not valid UTF-8.
pub fn read_regular_nonblock_to_string(path: &Path) -> io::Result<String> {
    let bytes = read_regular_nonblock(path)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Whether `err` is the non-regular-file refusal (`ENXIO`, or `EOPNOTSUPP` on
/// BSD/macOS sockets) returned by [`read_regular_nonblock`] or
/// [`open_nofollow`] for a pipe, socket, or device.
#[must_use]
pub fn is_non_regular_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(err.raw_os_error(), Some(libc::ENXIO | libc::EOPNOTSUPP))
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// Read one workspace file into a parsed document (via `syntax` + `model`).
/// Non-UTF-8 files are refused, never lossy-decoded (wire-contract §8 row 1) —
/// the refusal is `ErrorKind::InvalidData`, distinguishable from a missing
/// file (`NotFound`) so the dispatch boundary can split `invalid_utf8` from
/// `file_not_found`.
///
/// Follows symlinks to regular files; a pipe, socket, or device is refused
/// without waiting (`ENXIO`).
///
/// # Errors
/// I/O failure reading the file, or non-UTF-8 content (refused).
pub fn load(root: &WorkspaceRoot, rel_path: &Path) -> io::Result<model::Document> {
    let bytes = read_regular_nonblock(&root.0.join(rel_path))?;
    let raw = String::from_utf8(bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 content refused: {e}"),
        )
    })?;
    let nodes = syntax::parse(&raw);
    Ok(model::build(raw, nodes))
}

/// The canonical workspace-relative spelling of `path` — absolute or
/// root-relative argv alike — when it resolves inside `root`; `None` when it
/// resolves outside the root (no such spelling exists) or cannot be resolved
/// at all. The one respell computation: the write door's teaching
/// (`wire_serve::write::relative_respelling`) and the run doors' §2.1 receipt
/// keys both delegate here, so a taught spelling and a receipted spelling
/// cannot drift.
///
/// Both sides canonicalize, so symlinked prefixes (`/tmp` vs `/private/tmp`)
/// and `.`/`..`-bearing spellings resolve to one form; a missing leaf
/// resolves through its parent, so a not-yet-born file still gets its
/// spelling. The root itself (empty rel) is no page spelling — `None`.
#[must_use]
pub fn workspace_relative(root: &WorkspaceRoot, path: &str) -> Option<String> {
    let p = Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.0.join(p)
    };
    let canonical = fs::canonicalize(&abs).ok().or_else(|| {
        let parent = fs::canonicalize(abs.parent()?).ok()?;
        Some(parent.join(abs.file_name()?))
    })?;
    let base = fs::canonicalize(&root.0).unwrap_or_else(|_| root.0.clone());
    let rel = canonical.strip_prefix(&base).ok()?.to_str()?;
    (!rel.is_empty()).then(|| rel.to_owned())
}

/// Walk the corpus: every markdown file under the root, as root-relative paths,
/// sorted. This is the ADDRESSABLE set — dot-dir md files (`.github/README.md`)
/// are included, since they stay `load`-able even when ignored for hashing
/// (§12.1). Cold rebuild of the whole world model from this walk is the
/// recovery path. Symlinks are not followed.
///
/// # Errors
/// I/O failure traversing the root.
pub fn walk(root: &WorkspaceRoot) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk_dir(&root.0, &PathBuf::new(), &mut out)?;
    out.sort();
    Ok(out)
}

fn walk_dir(abs_dir: &Path, rel_dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        if file_type.is_dir() {
            walk_dir(&entry.path(), &rel, out)?;
        } else if file_type.is_file()
            && Path::new(&name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push(rel);
        }
    }
    Ok(())
}

/// The markdown the domain DECLINES yet the vault still shows: every md file
/// on a dot-free path that the §12 filter excludes — the custom-ignore class,
/// exactly, as sorted workspace-relative paths.
///
/// This is the enumerator for voices about declined pages (`mrd rules`'s
/// `not offered to registration` / `cannot be answered` blocks), and it walks
/// by the projection's own dir law: a dot-prefixed segment is never entered
/// and never reported ([`domain::dot_segment`] — the same spelling
/// [`hash_domain`]'s walk skips by), so a face fed from here can never caveat
/// a path the record projection refuses to serve (dogfood F11). Custom-ignored
/// DIRECTORIES are entered, never pruned: their files are exactly what this
/// walk exists to find. Contrast [`walk`], the ADDRESSABLE set, which keeps
/// dot-dir md files because they stay `load`-able.
///
/// A non-UTF-8 NAME is skipped — wire paths are UTF-8, so such a file is
/// unservable and unnameable alike.
///
/// # Errors
/// I/O failure loading the domain config or traversing the root.
pub fn declined_markdown(root: &WorkspaceRoot) -> io::Result<Vec<String>> {
    let domain = domain::Domain::load(root)?;
    let mut out = Vec::new();
    declined_dir(&root.0, "", &domain, &mut out)?;
    out.sort();
    Ok(out)
}

fn declined_dir(
    abs_dir: &Path,
    rel_dir: &str,
    domain: &domain::Domain,
    out: &mut Vec<String>,
) -> io::Result<()> {
    let rel_path = Path::new(rel_dir);
    for entry in list_dir(abs_dir, rel_path)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_path, "cannot be listed"))?;
        let name = entry.file_name();
        let file_type = entry.file_type().map_err(|e| {
            corpus_listing_refusal(&e, &rel_path.join(&name), "cannot be identified")
        })?;
        let Some(name) = name.to_str() else { continue };
        // Before the is_dir branch, so a dot FILE and a dot DIRECTORY are
        // declined by the same line — the user rung's own discipline.
        if domain::dot_segment(name) {
            continue;
        }
        let rel = if rel_dir.is_empty() {
            name.to_owned()
        } else {
            format!("{rel_dir}/{name}")
        };
        if file_type.is_dir() {
            declined_dir(&entry.path(), &rel, domain, out)?;
        } else if file_type.is_file()
            && matches!(
                domain.exclusion(Path::new(&rel)),
                Some(domain::ExclusionReason::CustomIgnore)
            )
        {
            out.push(rel);
        }
    }
    Ok(())
}

/// The OTHER declined class: every markdown file a dot-prefixed segment keeps
/// out of the hash domain (§12.1 rule 2) — the addressable set's dot class, as
/// sorted workspace-relative paths.
///
/// [`declined_markdown`] deliberately never enters a dot directory (dogfood
/// F11): the faces that voice the custom-ignore class must not caveat paths
/// the record projection refuses to serve. This enumeration is that guard's
/// counterpart for the one reader the projection argument does not cover: an
/// operator whose RULE page sits under a dot segment and silently governs
/// nothing (card rules-silent-nonregistration). Consumers narrow it through
/// the registrar before voicing — the population here is every dot-class md,
/// and a sentence about rule pages may only be made about pages that offer
/// themselves.
///
/// Only dot subtrees are entered — the dot-free tree is descended but its
/// files are never listed — the subtree collector is the user rung's own
/// ([`collect_declined_markdown`]), and a non-UTF-8 name is skipped exactly as
/// [`declined_markdown`] skips it.
///
/// # Errors
/// I/O failure traversing the root.
pub fn dot_declined_markdown(root: &WorkspaceRoot) -> io::Result<Vec<String>> {
    let mut declined = Vec::new();
    dot_declined_dir(&root.0, Path::new(""), &mut declined)?;
    let mut out: Vec<String> = declined
        .iter()
        .filter_map(|rel| rel.to_str().map(str::to_owned))
        .collect();
    out.sort();
    Ok(out)
}

/// Descend the dot-free tree looking for dot-prefixed entries; every md file
/// at or beneath one is declined. The dot test sits before the `is_dir`
/// branch, so a dot FILE and a dot DIRECTORY are declined by the same line —
/// the user rung's own discipline.
fn dot_declined_dir(abs_dir: &Path, rel_dir: &Path, declined: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if domain::dot_segment(name_str) {
            if file_type.is_dir() {
                collect_declined_markdown(&entry.path(), &rel, declined)?;
            } else if file_type.is_file()
                && Path::new(&name)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                declined.push(rel);
            }
            continue;
        }
        if file_type.is_dir() {
            dot_declined_dir(&entry.path(), &rel, declined)?;
        }
    }
    Ok(())
}

/// The disk behind the ambient root, as the question `model` asks — one
/// predicate, one owner, the same division [`domain::Domain`] answers
/// [`model::HashDomain`] under.
///
/// The colour plane needs it because **absence outranks domain membership**
/// (`wire-contract.md` §12.1, verdict-plane clause; session decision 0049): the
/// corpus map holds no out-of-domain path whether that path is on disk or
/// deleted, so only a read separates *present but unhashable* (grey) from
/// *genuinely gone* (red). `model` cannot name a filesystem, so it names the
/// trait and this answers it. [`WorkspaceRoot`] itself is the implementor —
/// the root IS the disk the ambient corpus was built from, and a second type
/// would be a second answer to one fact.
impl model::AmbientDisk for WorkspaceRoot {
    /// The path law first, then one `stat`.
    ///
    /// A path that does not spell a location strictly inside the root answers
    /// `None` — never `false`. `false` is a MEASURED absence that the colour
    /// plane renders as red `file-not-found`, and a path the engine refused to
    /// read is not a path the engine measured.
    fn exists(&self, rel: &str) -> Option<bool> {
        let path = Path::new(rel);
        if rel.is_empty()
            || !path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        Some(self.0.join(path).is_file())
    }
}

/// The directory user-scope rule pages live under, relative to the user scope.
pub const USER_RULES_DIR: &str = "rules";

/// The USER rung of the registration scope ladder: every rule-page candidate
/// under the user scope, as `(page path relative to the user scope, raw bytes)`.
///
/// `anchor` is the resolved `MERIDIAN.md` path (`config::resolve_path`), never
/// a guess made here. The user scope is the directory containing that file, and
/// an anchor that is not an existing file yields an empty user layer.
///
/// The user scope has no declared hash domain and on a real machine it is
/// `$HOME`, so the rung is bounded twice: no anchor ⇒ no user layer (never
/// widened into "walk `$HOME` and see"), and only [`USER_RULES_DIR`] is looked
/// at. Registration itself is still by tag.
///
/// The md-only + dot-segment floor of the hash domain (§12.1) applies:
/// non-markdown files never register, and a dot-prefixed segment is outside the
/// domain at any depth. Symlinks are not followed. Paths are returned
/// `rules/…`-prefixed and sorted.
///
/// # Errors
/// I/O failure reading the `rules/` tree once the anchor and the directory are
/// both present. An absent anchor and an absent `rules/` directory are answers,
/// not failures.
pub fn user_rule_pages(anchor: &Path) -> io::Result<DomainFiles> {
    let Some((rels, _declined)) = user_rules_traversal(anchor)? else {
        return Ok(Vec::new());
    };
    let Some(user_scope) = anchor.parent() else {
        return Ok(Vec::new());
    };
    let mut pages = Vec::with_capacity(rels.len());
    for rel in rels {
        // A rule page whose name has no UTF-8 spelling must not register
        // under a rewritten name (silent policy drift) — refuse loud instead
        // (merkle-spec §9 name truthfulness; the display form is escaped).
        let Some(rel_str) = rel.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "user rule page {} has a non-UTF-8 name and cannot be truthfully registered",
                    display_name(hash_name(&rel))
                ),
            ));
        };
        // Named for the same reason the non-UTF-8 arm above names its page:
        // the rung reads a whole tree, so an unnamed errno here indicts every
        // rule page at once.
        let bytes = read_regular_nonblock(&user_scope.join(&rel))
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be read"))?;
        pages.push((rel_str.to_owned(), bytes));
    }
    Ok(pages)
}

/// The markdown under the user `rules/` tree that the rung DECLINED to offer —
/// every page a dot-prefixed segment kept out, spelled `rules/…` exactly as
/// [`user_rule_pages`] spells what it keeps.
///
/// This exists because the rung's exclusion is SILENT at every face that reads
/// it: `mrd rules` printed `(no rules in effect)` at exit 0 with an empty stderr
/// for a rule page whose only defect was a dot in its path. An enumerator MAY
/// exclude what it cannot attest; it may never exclude SILENTLY (session
/// decision 0017). A face that wants to voice the drop needs the dropped
/// population, and it may not re-derive it — a second traversal beside this
/// one is two answers to "what did the rung decline", which is the defect one
/// level up.
///
/// ⛔ The dot test in [`walk_user_rules_dir`] sits BEFORE the `is_dir` branch,
/// so a dot-prefixed FILE and a dot-prefixed DIRECTORY are declined by the same
/// line and are ONE member of this population, not two.
///
/// # Errors
/// As [`user_rule_pages`]: I/O failure once the anchor and the directory are
/// both present. An absent anchor or `rules/` directory is an empty answer.
pub fn user_rule_pages_declined(anchor: &Path) -> io::Result<Vec<String>> {
    let Some(declined) = user_rules_traversal(anchor)?.map(|(_kept, declined)| declined) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<String> = declined
        .iter()
        .filter_map(|rel| rel.to_str().map(str::to_owned))
        .collect();
    out.sort();
    Ok(out)
}

/// The ONE traversal of the user rung, returning both views: what registered
/// and what a dot segment declined. `None` when there is no rung to walk at all
/// (no anchor, or no `rules/` beside it) — which is an answer, not a failure,
/// and is deliberately distinguishable from a rung that walked and found
/// nothing.
fn user_rules_traversal(anchor: &Path) -> io::Result<Option<(Vec<PathBuf>, Vec<PathBuf>)>> {
    if !anchor.is_file() {
        return Ok(None);
    }
    let Some(user_scope) = anchor.parent() else {
        return Ok(None);
    };
    let rules_dir = user_scope.join(USER_RULES_DIR);
    if !rules_dir.is_dir() {
        return Ok(None);
    }
    let mut kept = Vec::new();
    let mut declined = Vec::new();
    walk_user_rules_dir(
        &rules_dir,
        Path::new(USER_RULES_DIR),
        &mut kept,
        &mut declined,
    )?;
    kept.sort();
    declined.sort();
    Ok(Some((kept, declined)))
}

/// The user rung's traversal: markdown files under `rules/`, dot-segments
/// declined at any depth, symlinks not followed.
///
/// `declined` collects the markdown a dot segment kept out, so the rung can be
/// asked what it dropped without a second traversal disagreeing with this one.
/// A dot-prefixed DIRECTORY is descended for this purpose only — its pages are
/// still declined, and nothing beneath it can ever be re-included.
fn walk_user_rules_dir(
    abs_dir: &Path,
    rel_dir: &Path,
    out: &mut Vec<PathBuf>,
    declined: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        let is_markdown = Path::new(&name)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if name.to_string_lossy().starts_with('.') {
            // The declining line, unchanged in effect: this page does not
            // register. What is new is that it is RECORDED rather than dropped
            // on the floor.
            if file_type.is_dir() {
                collect_declined_markdown(&entry.path(), &rel, declined)?;
            } else if file_type.is_file() && is_markdown {
                declined.push(rel);
            }
            continue;
        }
        if file_type.is_dir() {
            walk_user_rules_dir(&entry.path(), &rel, out, declined)?;
        } else if file_type.is_file() && is_markdown {
            out.push(rel);
        }
    }
    Ok(())
}

/// Every markdown page beneath a declined directory. Nothing here can register
/// — the dot segment above it declines the whole subtree — so this walk only
/// ever feeds the declined population.
fn collect_declined_markdown(
    abs_dir: &Path,
    rel_dir: &Path,
    declined: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        if file_type.is_dir() {
            collect_declined_markdown(&entry.path(), &rel, declined)?;
        } else if file_type.is_file()
            && Path::new(&name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            declined.push(rel);
        }
    }
    Ok(())
}

/// The §12 hash domain: the files whose bytes enter the merkle root — md-only,
/// dot-segment-ignored, and custom-ignored removed. The filter gates HASHING,
/// never `load` — an ignored md file is absent here yet still addressable by
/// path (`hash ⊂ addressable`, §12.1).
///
/// This is its own traversal rather than `walk().filter()`: [`walk`] must keep
/// descending everywhere to keep `.github/README.md` addressable (§12.1), while
/// this walk may prune whole directories. Pruning is sound only where
/// re-inclusion is impossible — [`domain::Domain::prunes_dir`] declines
/// whenever a `!` rule could reach beneath. Dot-directories are pruned
/// structurally, since [`domain::Domain::contains`] holds the dot rule above
/// custom rules so no `!` can lift a dot path.
///
/// # Errors
/// I/O failure traversing the root.
pub fn hash_domain(root: &WorkspaceRoot, domain: &domain::Domain) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk_domain_dir(&root.0, &PathBuf::new(), domain, &mut out, None)?;
    out.sort();
    Ok(out)
}

/// [`hash_domain`]'s answer for the one file or directory at `rel`: the
/// members at or under it, sorted. Empty when nothing is there or the domain
/// excludes it. `rel` names no symlinked directory above it: the domain walk
/// follows none, so a member has no such name.
///
/// # Errors
/// I/O failure probing `rel` or traversing it.
pub fn hash_domain_under(
    root: &WorkspaceRoot,
    domain: &domain::Domain,
    rel: &Path,
) -> io::Result<Vec<PathBuf>> {
    let abs = root.0.join(rel);
    let kind = match fs::symlink_metadata(&abs) {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    if kind.is_dir() {
        if dir_excluded(domain, rel) {
            return Ok(out);
        }
        walk_domain_dir(&abs, rel, domain, &mut out, None)?;
        // The walk prunes from `rel` down; a rule on an ancestor is the
        // member's own answer.
        out.retain(|member| domain.contains(member));
        out.sort();
    } else if kind.is_file() && domain.contains(rel) {
        out.push(rel.to_path_buf());
    }
    Ok(out)
}

fn dir_excluded(domain: &domain::Domain, rel: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for comp in rel.components() {
        let std::path::Component::Normal(seg) = comp else {
            continue;
        };
        prefix.push(seg);
        if domain::dot_segment(&seg.to_string_lossy()) || domain.prunes_dir(&prefix) {
            return true;
        }
    }
    false
}

/// [`hash_domain_under`]'s `.canvas` carrier analogue: every `.canvas` file at
/// or under `rel` that sits inside `domain` (dot-segment and custom-ignore
/// applied, no symlinks followed), sorted. Empty when `rel` does not exist or
/// is excluded.
///
/// # Errors
/// I/O failure probing `rel` or traversing it.
pub fn canvas_domain_under(
    root: &WorkspaceRoot,
    domain: &domain::Domain,
    rel: &Path,
) -> io::Result<Vec<PathBuf>> {
    let abs = root.0.join(rel);
    let kind = match fs::symlink_metadata(&abs) {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    if kind.is_dir() {
        if dir_excluded(domain, rel) {
            return Ok(out);
        }
        walk_extension_dir(&abs, rel, domain, "canvas", &mut out)?;
        out.retain(|member| domain.path_exclusion(member).is_none());
        out.sort();
    } else if kind.is_file()
        && rel.extension().is_some_and(|e| e == "canvas")
        && domain.path_exclusion(rel).is_none()
    {
        out.push(rel.to_path_buf());
    }
    Ok(out)
}

fn walk_extension_dir(
    abs_dir: &Path,
    rel_dir: &Path,
    domain: &domain::Domain,
    ext: &str,
    out: &mut Vec<PathBuf>,
) -> io::Result<()> {
    caller::check()?;
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        if file_type.is_dir() {
            if domain::dot_segment(&name.to_string_lossy()) || domain.prunes_dir(&rel) {
                continue;
            }
            walk_extension_dir(&entry.path(), &rel, domain, ext, out)?;
        } else if file_type.is_file()
            && rel.extension().is_some_and(|e| e == ext)
            && domain.path_exclusion(&rel).is_none()
        {
            out.push(rel);
        }
    }
    Ok(())
}

/// [`DomainCache::backstop_snapshot`]'s answer: the observed scope, an `O(1)`
/// persistent snapshot of every recorded leaf, and the calibration used by
/// [`backstop_movers`] to evaluate trust unlocked.
#[derive(Debug, Clone)]
pub struct BackstopSnapshot {
    scope: domain::Scope,
    leaves: cow_map::CowMap<PathBuf, LeafSeen>,
    calibration: Option<stable::Calibration>,
}

impl BackstopSnapshot {
    /// The scope the memo last observed under — what the backstop walks, and
    /// what a fresh config load must equal for the walk to mean anything.
    #[must_use]
    pub fn scope(&self) -> &domain::Scope {
        &self.scope
    }

    /// The §6.2 timestamp-granularity calibration captured with this snapshot.
    #[must_use]
    pub fn calibration(&self) -> Option<&stable::Calibration> {
        self.calibration.as_ref()
    }

    /// The recorded §12.2 leaf digest for `rel`, if present in this snapshot.
    #[must_use]
    pub fn leaf_digest(&self, rel: &Path) -> Option<[u8; 32]> {
        self.leaves.get(rel).map(|seen| seen.digest)
    }

    /// Return a settled [`GuardedLeafRead`] from this snapshot when `on_disk`
    /// matches the memo's recorded [`StatKey`] and stands strictly outside the
    /// §6.2 racy window. Returns `None` when absent, moved, uncalibrated, or
    /// racy — the caller must read live bytes from disk.
    #[must_use]
    pub fn trusted_guarded_read(&self, rel: &Path, on_disk: &StatKey) -> Option<GuardedLeafRead> {
        let seen = self.leaves.get(rel)?;
        if seen.key != *on_disk {
            return None;
        }
        match (&self.calibration, seen.seen) {
            (Some(stable::Calibration::Measured { granule_ns }), Some(at))
                if !stable::racy(on_disk, at, *granule_ns) =>
            {
                Some(GuardedLeafRead {
                    key: seen.key,
                    digest: seen.digest,
                    seen: Some(at),
                })
            }
            _ => None,
        }
    }
}

/// The push plane's backstop pass (merkle-spec §6.7, detect row), run with NO
/// memo lock: walk the snapshot's domain, stat every member, and name each
/// member whose disk state disagrees with the snapshot — present but not
/// recorded, recorded but gone, or a moved key (and every row the floor would
/// not trust on a key match) whose bytes hash to another digest. A member
/// that vanishes between walk and stat is named too; the feed apply decides
/// its fate.
///
/// The names are dirty HINTS for the feed's additional-feed door (§6.4): a
/// name only adds work to the next apply, which re-reads it under the memo
/// lock. Nothing here decides currency or trust.
///
/// # Errors
/// I/O failure walking the root or statting a member.
pub fn backstop_movers(
    root: &WorkspaceRoot,
    snapshot: &BackstopSnapshot,
) -> io::Result<Vec<PathBuf>> {
    let mut cal = snapshot.calibration.clone();
    let trust = trust_context_with(root, &mut cal);
    let on_disk = hash_domain(root, &snapshot.scope.domain)?;
    let mut movers = Vec::new();
    for rel in &on_disk {
        caller::check()?;
        let Some(key) = StatKey::of_path(&root.0.join(rel))? else {
            movers.push(rel.clone());
            continue;
        };
        let Some(seen) = snapshot.leaves.get(rel) else {
            movers.push(rel.clone());
            continue;
        };
        let reread = !trust.trusts(&seen.key, seen.seen);
        if seen.key == key && !reread {
            continue;
        }
        match read_regular_nonblock(&root.0.join(rel)) {
            Ok(bytes) if model::leaf_digest(&bytes) == seen.digest => {}
            _ => movers.push(rel.clone()),
        }
    }
    // Both sides are sorted: the members recorded but no longer walked.
    let mut walked = on_disk.iter().peekable();
    for rel in snapshot.leaves.keys() {
        while walked.next_if(|w| *w < rel).is_some() {}
        if walked.peek() != Some(&rel) {
            movers.push(rel.clone());
        }
    }
    Ok(movers)
}

/// One markdown file under the root that the hash domain does not carry, as
/// [`domain_snapshot_with_excluded`]'s walk lists it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExcludedMarkdown {
    /// The workspace-relative path.
    pub rel: String,
    /// Whether the file is in [`declined_markdown`]'s class — excluded by a
    /// custom ignore rule, so on a dot-free path. The other class is the
    /// dot-segment one.
    pub declined: bool,
}

/// Record `rel` when it is markdown the domain excludes for `why`. A non-UTF-8
/// path is skipped: wire paths are UTF-8.
fn note_excluded(rel: &Path, why: domain::ExclusionReason, out: &mut Vec<ExcludedMarkdown>) {
    if why == domain::ExclusionReason::NonMarkdown {
        return;
    }
    if let Some(rel) = rel.to_str() {
        out.push(ExcludedMarkdown {
            rel: rel.to_owned(),
            // The dot rule is checked before the custom rules, so a custom
            // ignore is only ever the answer on a dot-free path.
            declined: why == domain::ExclusionReason::CustomIgnore,
        });
    }
}

/// Everything under a directory the domain walk does not enter — a
/// dot-prefixed or pruned one — listed for [`ExcludedMarkdown`]. Each file is
/// still asked of the domain, so the list holds exactly the markdown
/// [`domain::Domain::contains`] refuses. A directory that will not list
/// contributes nothing: these files are outside the hashed walk.
fn walk_excluded_dir(
    abs_dir: &Path,
    rel_dir: &Path,
    domain: &domain::Domain,
    out: &mut Vec<ExcludedMarkdown>,
) -> io::Result<()> {
    caller::check()?;
    let Ok(entries) = fs::read_dir(abs_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let rel = rel_dir.join(entry.file_name());
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_excluded_dir(&entry.path(), &rel, domain, out)?;
        } else if file_type.is_file()
            && let Some(why) = domain.exclusion(&rel)
        {
            note_excluded(&rel, why, out);
        }
    }
    Ok(())
}

fn walk_domain_dir(
    abs_dir: &Path,
    rel_dir: &Path,
    domain: &domain::Domain,
    out: &mut Vec<PathBuf>,
    mut excluded: Option<&mut Vec<ExcludedMarkdown>>,
) -> io::Result<()> {
    caller::check()?;
    for entry in list_dir(abs_dir, rel_dir)? {
        let entry = entry.map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| corpus_listing_refusal(&e, &rel, "cannot be identified"))?;
        if file_type.is_dir() {
            // Dot-segment: structurally outside the hash domain at any depth.
            if domain::dot_segment(&name.to_string_lossy()) || domain.prunes_dir(&rel) {
                if let Some(excluded) = excluded.as_deref_mut() {
                    walk_excluded_dir(&entry.path(), &rel, domain, excluded)?;
                }
                continue;
            }
            walk_domain_dir(&entry.path(), &rel, domain, out, excluded.as_deref_mut())?;
        } else if file_type.is_file() {
            match domain.exclusion_in_walked_dir(&rel) {
                None => out.push(rel),
                Some(why) => {
                    if let Some(excluded) = excluded.as_deref_mut() {
                        note_excluded(&rel, why, excluded);
                    }
                }
            }
        }
    }
    Ok(())
}

/// The hash domain's walk with the md-only floor swapped for one other
/// extension: the same directory pruning, the same dot-segment and custom-ignore
/// rules, membership decided case-exactly on the final extension of the name
/// READ FROM THE DIRECTORY.
///
/// Two carriers take it — `.base` (`base-projection.md` §3) and `.canvas`
/// (`move.md` §4 class 5) — and they share this one walk so that a custom
/// ignore which moves markdown membership moves theirs in the same edit. The
/// case-exactness is the 2026-08-14 ruling: a case-folding match would canonize
/// a typo on APFS.
///
/// A directory that will not enumerate contributes nothing — absence, the
/// standing posture for an unlistable directory in a non-hashed walk. The
/// result's `complete` says whether the walk saw everything: `false` when a
/// directory would not list or an entry could not be identified, so a caller
/// that keeps a walk can refuse to keep a partial one (`base-projection.md`
/// §7). `kept` spares the listing of a directory that has not moved.
///
/// Members come back in path order.
pub(crate) fn walk_extension(
    root: &WorkspaceRoot,
    domain: &domain::Domain,
    ext: &str,
    kept: &Listings,
) -> io::Result<listing::Found> {
    let scan = listing::scan_tree(
        &kept.prior(),
        &root.0,
        listing::Posture::Lenient,
        |rel_dir, entries| {
            let mut members = Vec::new();
            let mut subdirs = Vec::new();
            for entry in entries {
                // A non-UTF-8 name matches no extension we serve, and could not be
                // served as a wire path even if it did.
                let Some(name) = entry.name.to_str() else {
                    continue;
                };
                let rel = rel_dir.join(name);
                if entry.is_dir {
                    if !domain::dot_segment(name) && !domain.prunes_dir(&rel) {
                        subdirs.push(rel);
                    }
                } else if extension_member(entry, &rel, domain, ext) {
                    members.push(rel);
                }
            }
            (members, subdirs)
        },
    )?;
    let mut rels: Vec<PathBuf> = scan.found.into_iter().flat_map(|(_, m)| m).collect();
    rels.sort();
    Ok(listing::Found {
        rels,
        complete: scan.err.is_none(),
        enumerated: scan.enumerated,
    })
}

/// Whether [`walk_extension`] takes this entry of a directory it walks.
fn extension_member(entry: &DirEntryKind, rel: &Path, domain: &domain::Domain, ext: &str) -> bool {
    entry.is_file && rel.extension().is_some_and(|e| e == ext) && in_extension_domain(domain, rel)
}

/// The membership predicate for a FILE whose name already carries the walked
/// extension: the hash domain's rules with the md-only floor stepped over.
///
/// [`domain::Domain::exclusion`] answers `NonMarkdown` first for every such
/// path, so the floor is skipped here and the other two rules — dot-segment and
/// custom-ignore — are asked exactly as the hash domain asks them. Asking
/// through the domain's own `exclusion` keeps ONE rule surface.
pub(crate) fn in_extension_domain(domain: &domain::Domain, rel: &Path) -> bool {
    domain.path_exclusion(rel).is_none()
}

/// A cheap, stat-only fingerprint of the hash domain: the same walk
/// [`hash_domain`] runs, folded over each file's `(relative path, mtime, size)`
/// instead of its bytes. Never a correctness signal — a change detector that
/// pays one `stat` per domain file and reads no content.
///
/// Equality means "no file's path, size, or mtime moved" — evidence of an
/// unchanged corpus, not proof (a write restoring the previous size within the
/// filesystem's mtime granularity is invisible). So it may only gate work that
/// is pure latency, such as skipping a pre-warm sweep; it must never stand in
/// for the content root, which stays the warm-engine reuse key and the only
/// thing a served answer is stamped with.
///
/// # Errors
/// I/O failure loading the domain config or traversing the root.
pub fn domain_stat_signature(root: &WorkspaceRoot) -> io::Result<u64> {
    let domain = domain::Domain::load(root)?;
    let rels = hash_domain(root, &domain)?;
    // FNV-1a, not the production merkle fold: a non-cryptographic fold over
    // stat metadata cannot be mistaken for a second, weaker root.
    let mut fold = FNV_OFFSET;
    let mut eat = |bytes: &[u8]| {
        for byte in bytes {
            fold ^= u64::from(*byte);
            fold = fold.wrapping_mul(FNV_PRIME);
        }
    };
    let asker = caller::asker();
    eat(&(rels.len() as u64).to_le_bytes());
    for (i, rel) in rels.iter().enumerate() {
        if i.is_multiple_of(64) {
            asker.check()?;
        }
        let meta = fs::symlink_metadata(root.0.join(rel))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        eat(hash_name(rel));
        eat(&mtime.to_le_bytes());
        eat(&meta.len().to_le_bytes());
    }
    Ok(fold)
}

/// FNV-1a 64-bit offset basis and prime, for [`domain_stat_signature`]'s fold.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// The identity one file must keep for a cached §12.2 leaf digest to be reused:
/// `(device, inode, size, mtime, ctime)`, each at the resolution the filesystem
/// reports.
///
/// `ctime` is what makes this worth trusting. `mtime` alone is settable
/// (`utimes(2)`), so a writer can restore it; `ctime` is bumped by the kernel on
/// every inode change and no API sets it, so a same-size in-place rewrite that
/// forges an unchanged `mtime` still moves `ctime`. `dev`/`ino` catch the path
/// being re-pointed at a different file.
///
/// Same standing as [`domain_stat_signature`]: evidence, not proof. It gates
/// re-READING a file whose content is already hashed — never what a committed
/// answer is stamped with. The write path folds from bytes
/// ([`domain_snapshot`]), so a memo that ever disagreed with disk refuses the
/// commit instead of landing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatKey {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl StatKey {
    /// The identity of `meta`.
    #[must_use]
    pub fn of(meta: &fs::Metadata) -> StatKey {
        use std::os::unix::fs::MetadataExt as _;
        StatKey {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// The raw identity fields, for [`digestmemo`]'s line codec. Crate-only:
    /// the fields stay private so no consumer grows an opinion about them.
    pub(crate) fn raw_parts(&self) -> (u64, u64, u64, (i64, i64), (i64, i64)) {
        (self.dev, self.ino, self.size, self.mtime, self.ctime)
    }

    /// Rebuild an identity from [`StatKey::raw_parts`]'s fields (the memo's
    /// deserialization arm).
    pub(crate) fn from_raw_parts(
        dev: u64,
        ino: u64,
        size: u64,
        mtime: (i64, i64),
        ctime: (i64, i64),
    ) -> StatKey {
        StatKey {
            dev,
            ino,
            size,
            mtime,
            ctime,
        }
    }

    /// The deliberately-spoiled memo identity (merkle-spec §6.2: "or its
    /// memo entry deliberately spoiled"): matches no file any filesystem
    /// reports, so the next observation re-reads the member instead of
    /// trusting a stat raced by the write that minted the entry.
    pub(crate) fn spoiled() -> StatKey {
        StatKey {
            dev: u64::MAX,
            ino: u64::MAX,
            size: u64::MAX,
            mtime: (i64::MIN, i64::MIN),
            ctime: (i64::MIN, i64::MIN),
        }
    }

    /// The identity of the file at `abs`, or `None` when nothing is there.
    /// Symlinks are not followed, matching the domain walk.
    ///
    /// # Errors
    /// I/O failure other than the file being absent.
    pub fn of_path(abs: &Path) -> io::Result<Option<StatKey>> {
        match fs::symlink_metadata(abs) {
            Ok(meta) => Ok(Some(StatKey::of(&meta))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A resident memo of the hash domain's §12.2 leaf digests, keyed by
/// [`StatKey`] — the daemon's currency check.
///
/// The corpus root is re-derived far more often than the corpus changes: every
/// wire round trip needs to know the warm engine is still current, and the only
/// honest answer was to re-read and re-fold every domain byte. This holds
/// `blake3(raw)` per file instead, so a currency pass costs one `stat` per
/// domain member and reads only the members whose identity moved — O(corpus) in
/// `stat`s, O(changed) in bytes.
///
/// It is a cache of a pure function ([`model::leaf_digest`]) and holds exactly
/// one generation. It retains no history and answers no as-of question: there
/// is nothing here to select a version from.
///
/// # The §6.3 stamp plane
/// Each resident directory node carries `last_seq` — the highest journal seq
/// beneath it — maintained HERE, by the same guarded write path that
/// maintains the digests, so the hash instrument audits the stamp instrument
/// and the two cannot drift silently (the ZFS `hole_birth` lesson). Once
/// [`bind_stamps`](Self::bind_stamps) installs a journal binding, every tree
/// advance — own-write overlay, feed apply, an observation absorbing foreign
/// change — stamps the touched ancestor chains with `clock() + 1`: one past
/// the journal tip at the instant of the advance, which is exactly the seq a
/// choke-point commit's frame will carry, and for an unjournaled advance a
/// value strictly greater than every token minted before it — the compare
/// can only degrade, never false-pass. [`stamp_untouched`](Self::stamp_untouched)
/// answers the fast-path fact; the EVENT-STREAM vouch that makes a stamp
/// answer legal (merkle-spec §6.3/§6.4 — cookie barrier, loss-free feed) is
/// the caller's to establish, never assumed here.
/// How often a bounded acquisition re-tries before its deadline. Short enough
/// that a freed mutex is taken promptly, long enough that a contended one does
/// not spin a core; the wait is measured in seconds, so this costs at most a
/// few hundred polls per door.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Guard returned by [`lock_memo`], [`lock_memo_for_caller`], and
/// [`lock_within`]. Releases the wrapped mutex on drop and wakes the next
/// queued waiter on its [`std::sync::Condvar`] stripe immediately instead of
/// letting watched callers sleep out a polling interval.
pub struct MemoGuard<'a, T> {
    guard: Option<std::sync::MutexGuard<'a, T>>,
    stripe: &'static WaitStripe,
}

impl<T> std::ops::Deref for MemoGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.as_ref().expect("memo guard held until drop")
    }
}

impl<T> std::ops::DerefMut for MemoGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("memo guard held until drop")
    }
}

impl<T> Drop for MemoGuard<'_, T> {
    fn drop(&mut self) {
        self.guard.take();
        self.stripe.notify_release();
    }
}

struct WaitState {
    next_ticket: u64,
    queues: std::collections::HashMap<usize, VecDeque<u64>>,
}

struct WaitStripe {
    waiters: AtomicUsize,
    state: std::sync::Mutex<WaitState>,
    released: std::sync::Condvar,
}

impl WaitStripe {
    fn notify_release(&self) {
        if self.waiters.load(Ordering::SeqCst) > 0 {
            let _guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            self.released.notify_all();
        }
    }
}

fn wait_stripe(addr: usize) -> &'static WaitStripe {
    static STRIPES: std::sync::OnceLock<[WaitStripe; 64]> = std::sync::OnceLock::new();
    let stripes = STRIPES.get_or_init(|| {
        std::array::from_fn(|_| WaitStripe {
            waiters: AtomicUsize::new(0),
            state: std::sync::Mutex::new(WaitState {
                next_ticket: 0,
                queues: std::collections::HashMap::new(),
            }),
            released: std::sync::Condvar::new(),
        })
    });
    let idx = ((addr >> 4) ^ (addr >> 12)) & 63;
    &stripes[idx]
}

fn try_lock_adopted<T>(mutex: &std::sync::Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

fn dequeue_ticket(state: &mut WaitState, stripe: &WaitStripe, addr: usize, ticket: u64) {
    let mut was_front = false;
    let mut empty = false;
    if let Some(queue) = state.queues.get_mut(&addr) {
        was_front = queue.front() == Some(&ticket);
        if let Some(pos) = queue.iter().position(|entry| *entry == ticket) {
            queue.remove(pos);
        }
        empty = queue.is_empty();
    }
    if empty {
        state.queues.remove(&addr);
    }
    stripe.waiters.fetch_sub(1, Ordering::SeqCst);
    if was_front && !empty {
        stripe.released.notify_all();
    }
}

#[cfg(test)]
pub(crate) struct TestQueuedWaiter {
    stripe: &'static WaitStripe,
    addr: usize,
    ticket: u64,
}

#[cfg(test)]
impl Drop for TestQueuedWaiter {
    fn drop(&mut self) {
        let mut state = self
            .stripe
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        dequeue_ticket(&mut state, self.stripe, self.addr, self.ticket);
    }
}

/// Deterministically park a queued ticket on `mutex`'s wait stripe without
/// holding `mutex` itself, modeling the window between an unlock and the front
/// waiter waking up.
#[cfg(test)]
pub(crate) fn enqueue_parked_waiter_for_test<T>(mutex: &std::sync::Mutex<T>) -> TestQueuedWaiter {
    let addr = std::ptr::from_ref(mutex).addr();
    let stripe = wait_stripe(addr);
    let mut state = stripe.state.lock().unwrap_or_else(PoisonError::into_inner);
    let ticket = state.next_ticket;
    state.next_ticket = state.next_ticket.wrapping_add(1);
    state.queues.entry(addr).or_default().push_back(ticket);
    stripe.waiters.fetch_add(1, Ordering::SeqCst);
    drop(state);
    TestQueuedWaiter {
        stripe,
        addr,
        ticket,
    }
}

fn lock_memo_queued<T>(
    mutex: &std::sync::Mutex<T>,
    budget: Option<std::time::Duration>,
    check_caller: bool,
) -> io::Result<MemoGuard<'_, T>> {
    let wait = timing::op::phase("memo.wait");
    let addr = std::ptr::from_ref(mutex).addr();
    let stripe = wait_stripe(addr);
    if stripe.waiters.load(Ordering::Acquire) == 0
        && let Some(guard) = try_lock_adopted(mutex)
    {
        wait.stop();
        return Ok(MemoGuard {
            guard: Some(guard),
            stripe,
        });
    }
    let deadline = budget.map(|b| std::time::Instant::now() + b);
    let mut state = stripe.state.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.queues.contains_key(&addr)
        && let Some(guard) = try_lock_adopted(mutex)
    {
        drop(state);
        wait.stop();
        return Ok(MemoGuard {
            guard: Some(guard),
            stripe,
        });
    }
    let ticket = state.next_ticket;
    state.next_ticket = state.next_ticket.wrapping_add(1);
    state.queues.entry(addr).or_default().push_back(ticket);
    stripe.waiters.fetch_add(1, Ordering::SeqCst);
    let taken = loop {
        let is_front = state
            .queues
            .get(&addr)
            .and_then(VecDeque::front)
            .is_some_and(|front| *front == ticket);
        if is_front && let Some(guard) = try_lock_adopted(mutex) {
            break Ok(MemoGuard {
                guard: Some(guard),
                stripe,
            });
        }
        if let (Some(budget), Some(deadline)) = (budget, deadline)
            && deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
        {
            if let Some(guard) = try_lock_adopted(mutex) {
                break Ok(MemoGuard {
                    guard: Some(guard),
                    stripe,
                });
            }
            break Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("the mutex stayed held for the whole {budget:?} budget"),
            ));
        }
        if check_caller && let Err(gone) = caller::check() {
            break Err(gone);
        }
        let step = match deadline {
            Some(deadline) => {
                LOCK_POLL.min(deadline.saturating_duration_since(std::time::Instant::now()))
            }
            None => LOCK_POLL,
        };
        state = stripe
            .released
            .wait_timeout(state, step)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    };
    dequeue_ticket(&mut state, stripe, addr, ticket);
    drop(state);
    wait.stop();
    taken
}

/// Acquire `mutex`, waiting at most `budget` — `None` waits as long as someone
/// waits for this thread's work ([`lock_memo_for_caller`], the read plane).
///
/// # Why a bound exists at all
///
/// A door that holds a caller's deadline cannot also make an unbounded wait:
/// when the wait outlives the deadline, the CLIENT is what ends the call, and
/// a client that gave up cannot say whether the write landed. The workspace
/// write flock already refuses rather than waits for exactly this reason
/// ([`WriteLock::acquire`] is `LOCK_NB` — *"it never waits, so a hung holder
/// can never make callers hang"*). This is the same discipline for the other
/// resource a write door must take: the shared [`DomainCache`] mutex.
///
/// A poisoned mutex is adopted ([`PoisonError::into_inner`]), matching every
/// other acquisition of these memos: the data is a cache, and a panicking
/// holder leaves it stale, never torn.
///
/// # Errors
/// [`io::ErrorKind::WouldBlock`] when `budget` elapsed without the mutex
/// coming free — the same kind the flock refuses with, so one mapping at the
/// wire edge serves both. The error of [`caller::check`] when nobody waits for
/// this thread's work any more.
///
/// The wait is the `memo.wait` phase of the served op's slow-op ledger
/// (`docs/run-plane.md` § The slow-op line); a wait that expires is charged
/// too.
pub fn lock_within<T>(
    mutex: &std::sync::Mutex<T>,
    budget: Option<std::time::Duration>,
) -> io::Result<MemoGuard<'_, T>> {
    match budget {
        None => lock_memo_for_caller(mutex),
        Some(budget) => lock_memo_queued(mutex, Some(budget), true),
    }
}

/// Acquire a domain memo for as long as someone waits for this thread's work.
/// Watched and unwatched callers share one FIFO [`std::sync::Condvar`] queue
/// per mutex so an unlock wakes the next waiter directly and parked threads
/// cannot starve watched readers.
///
/// # Errors
/// The error of [`caller::check`].
pub fn lock_memo_for_caller<T>(mutex: &std::sync::Mutex<T>) -> io::Result<MemoGuard<'_, T>> {
    lock_memo_queued(mutex, None, caller::watched())
}

/// Acquire a domain memo with no bound and no way out: for work that is
/// finished whoever waits for it. A poisoned memo is adopted, as at every
/// other acquisition.
/// The wait is the slow-op ledger's `memo.wait` phase.
pub fn lock_memo<T>(mutex: &std::sync::Mutex<T>) -> MemoGuard<'_, T> {
    lock_memo_queued(mutex, None, false)
        .unwrap_or_else(|e| unreachable!("an unbounded unwatched memo lock cannot fail: {e}"))
}

/// Maximum distinct overlay path mutations tracked for lock-free sweep merges.
/// Deduplicated by path so repeated writes to hot files never overflow; cleared
/// immediately once no unlocked sweep is active.
const RECENT_OVERLAY_CAP: usize = 65_536;

/// Maximum leaf-change entries retained in [`DomainCache`]'s monotonic leaf
/// change log for `O(moved)` warm-build deltas (`leaf_delta_plan`).
const LEAF_LOG_CAP: usize = 65_536;

/// Maximum served `MerkleRoot` → `leaf_seq` mappings retained for exact-root
/// delta lookup.
const ROOT_HISTORY_CAP: usize = 128;

/// Monotonic identity assigned to each `DomainCache` instance so an unlocked
/// floor sweep detects a whole-memo swap (`Applied::Rebaselined`).
static NEXT_DOMAIN_CACHE_ID: AtomicU64 = AtomicU64::new(1);

/// Monotonic cross-thread order counter comparing when an off-lock observation
/// (an unwatched directory look or an unlocked feed apply) began against when
/// an unlocked floor sweep was prepared.
static NEXT_OBSERVATION_ORDER: AtomicU64 = AtomicU64::new(1);

/// Strictly increasing cross-thread order token for ordering off-lock
/// observations against unlocked floor sweeps on [`DomainCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct ObservationOrder(u64);

impl ObservationOrder {
    /// Sentinel strictly earlier than every real `ObservationOrder::now()` call,
    /// used when a caller lacks a pre-read stamp (conservatively treated as
    /// overlapped with any in-flight floor sweep).
    pub const ZERO: Self = Self(0);

    /// Capture a fresh order token strictly greater than every earlier call in
    /// the happens-before order.
    #[must_use]
    pub fn now() -> Self {
        Self(NEXT_OBSERVATION_ORDER.fetch_add(1, Ordering::SeqCst))
    }
}

/// RAII counter for in-flight unlocked sweeps and applies on a [`DomainCache`].
#[derive(Debug)]
struct SweepGuard {
    active: Arc<AtomicUsize>,
    floor: Option<Arc<AtomicUsize>>,
}

impl Drop for SweepGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        if let Some(floor) = &self.floor {
            floor.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[derive(Debug, Default)]
struct DeferFeedAbsorbState {
    count: AtomicUsize,
    state: std::sync::Mutex<usize>,
    cvar: std::sync::Condvar,
}

/// RAII counter held during a retrying unlocked floor sweep (`attempt >= 1`)
/// so concurrent unlocked feed applies defer their `FeedAbsorb` mutations until
/// the retry sweep commits, bounding convergence to at most two sweeps under
/// steady external write load while keeping `Mutex<DomainCache>` unlocked.
#[derive(Debug)]
pub struct DeferFeedAbsorbGuard(Arc<DeferFeedAbsorbState>);

impl Drop for DeferFeedAbsorbGuard {
    fn drop(&mut self) {
        let mut count = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.saturating_sub(1);
        let remaining = *count;
        self.0.count.store(remaining, Ordering::Release);
        if remaining == 0 {
            self.0.cvar.notify_all();
        }
    }
}

/// Lock-free wait handle for callers whose unlocked `feed::apply` was deferred
/// while a retrying floor sweep held [`DeferFeedAbsorbGuard`].
#[derive(Debug, Clone)]
pub struct DeferFeedAbsorbWaiter(Arc<DeferFeedAbsorbState>);

impl DeferFeedAbsorbWaiter {
    /// Wait without holding `Mutex<DomainCache>` until all active
    /// [`DeferFeedAbsorbGuard`]s drop, respecting caller cancellation and an
    /// optional `deadline`.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::WouldBlock`] if `deadline` elapses before all
    /// guards drop, or the caller-cancellation error from [`caller::check`].
    pub fn wait_until_resumed(&self, deadline: Option<std::time::Instant>) -> io::Result<()> {
        let mut count = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        while *count > 0 {
            drop(count);
            caller::check()?;
            let slice = match deadline {
                Some(end) => {
                    let rem = end.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "feed absorb deferred for retrying floor sweep",
                        ));
                    }
                    rem.min(std::time::Duration::from_millis(50))
                }
                None => std::time::Duration::from_millis(50),
            };
            let guard = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            if *guard == 0 {
                return Ok(());
            }
            let (next, _) = self
                .0
                .cvar
                .wait_timeout(guard, slice)
                .unwrap_or_else(PoisonError::into_inner);
            count = next;
        }
        Ok(())
    }
}

/// An `O(1)` persistent snapshot of [`DomainCache`]'s leaf set, safe to walk
/// or diff completely outside `Mutex<DomainCache>`.
#[derive(Debug, Clone)]
pub struct LeafSnapshot {
    leaves: cow_map::CowMap<PathBuf, LeafSeen>,
}

impl LeafSnapshot {
    /// Number of members in the snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.leaves.len()
    }

    /// Whether the snapshot holds no members.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    /// Ordered iterator over `(&PathBuf, [u8; 32])` leaf digests.
    pub fn iter_digests(&self) -> impl Iterator<Item = (&PathBuf, [u8; 32])> {
        self.leaves.iter().map(|(rel, entry)| (rel, entry.digest))
    }

    /// Materialize the leaf map outside the memo lock.
    #[must_use]
    pub fn leaf_digests(&self) -> model::Leaves {
        self.leaves
            .iter()
            .map(|(rel, entry)| (rel.clone(), entry.digest))
            .collect()
    }

    /// Materialize the UTF-8 `String`-keyed leaf map outside the memo lock.
    #[must_use]
    pub fn to_string_leaves(&self) -> BTreeMap<String, [u8; 32]> {
        self.leaves
            .iter()
            .filter_map(|(rel, entry)| rel.to_str().map(|s| (s.to_owned(), entry.digest)))
            .collect()
    }

    /// Full ordered merge against `prior`, run completely off the memo lock.
    #[must_use]
    pub fn leaf_delta(&self, prior: &model::Leaves) -> Vec<LeafMove> {
        leaf_delta(prior, self.iter_digests())
    }

    /// Look up one cached member's leaf digest in the snapshot without holding
    /// `Mutex<DomainCache>`.
    #[must_use]
    pub fn digest_of(&self, rel: &Path) -> Option<[u8; 32]> {
        self.leaves.get(rel).map(|entry| entry.digest)
    }

    /// Bounded prefix lookup over the snapshot's leaves: returns `None` as soon
    /// as more than `limit` cached members match `prefix`.
    #[must_use]
    pub fn members_under_capped(&self, prefix: &Path, limit: usize) -> Option<Vec<PathBuf>> {
        let mut out = Vec::new();
        for (rel, _) in self
            .leaves
            .range_from(prefix)
            .take_while(|(rel, _)| rel.starts_with(prefix))
        {
            if out.len() >= limit {
                return None;
            }
            out.push(rel.clone());
        }
        Some(out)
    }
}

/// Snapshot captured under `Mutex<DomainCache>` before dropping the mutex for
/// an unlocked `feed::apply` disk-read phase. Reuses `active_sweeps` and
/// `recent_overlay_paths` so concurrent write-door overlays are detected at
/// commit and never regressed by older off-lock reads.
#[derive(Debug)]
pub struct UnlockedApplySnap {
    instance_id: u64,
    next_sweep_start_seq: u64,
    observe_seq: u64,
    membership_seq: u64,
    mut_seq: u64,
    prefix_seq: u64,
    started_order: ObservationOrder,
    guard: SweepGuard,
}

impl UnlockedApplySnap {
    /// The cross-thread order captured when this unlocked apply was prepared.
    #[must_use]
    pub const fn started_order(&self) -> ObservationOrder {
        self.started_order
    }
}

/// What changed on [`DomainCache`] between [`DomainCache::begin_unlocked_apply`]
/// and [`DomainCache::finish_unlocked_apply`].
#[derive(Debug)]
pub enum UnlockedApplyDiff {
    /// No concurrent mutation touched the memo while unlocked.
    Clean,
    /// Only leaf overlays/removals landed while unlocked (no floor sweep,
    /// membership change, or memo swap). Any path in this set must not be
    /// overwritten with an older off-lock read.
    ConcurrentPaths(std::collections::BTreeSet<PathBuf>),
    /// A floor sweep (`observe_seq`), membership change (`membership_seq`),
    /// memo swap (`instance_id`), or overlay-tracker overflow occurred.
    Invalidated {
        /// `true` when `membership_seq` advanced (e.g. concurrent `overlay_config`).
        membership_changed: bool,
    },
}

/// Result of [`DomainCache::root_moves_plan`]: either the exact `O(moved)`
/// paths whose leaf moved in the memo since `since_root` (each with its
/// current digest, or `None` if removed), or an `O(1)` [`LeafSnapshot`]
/// fallback for off-lock full diffing when `since_root` is outside the
/// retained leaf-change log.
#[derive(Debug)]
pub enum RootMovesPlan {
    /// Computed in `O(moved log corpus)` directly from the leaf-change log.
    Ready(Vec<LeafMove>),
    /// Prior root absent from the journal or log evicted past it: release the
    /// mutex and resolve from the persistent snapshot off-lock.
    Fallback(LeafSnapshot),
}

/// Result of [`DomainCache::leaf_delta_plan`]: either the exact `O(moved)`
/// movers computed under the memo lock from the leaf-change journal, or an
/// `O(1)` persistent snapshot so the caller drops `Mutex<DomainCache>` before
/// running the full `O(corpus)` [`LeafSnapshot::leaf_delta`] unlocked.
#[derive(Debug)]
pub enum LeafDeltaPlan {
    /// Computed in `O(moved log corpus)` directly from the leaf-change log.
    Ready(Vec<LeafMove>),
    /// Prior root absent from the journal (cold start, diverged build,
    /// restored parse cache, re-baseline, or evicted history): release the
    /// mutex and call [`LeafDeltaPlan::into_moves`] off-lock.
    Fallback(LeafSnapshot),
}

impl LeafDeltaPlan {
    /// Resolve the plan into sorted `Vec<LeafMove>`, running any fallback
    /// merge off the caller's mutex.
    #[must_use]
    pub fn into_moves(self, prior: &model::Leaves) -> Vec<LeafMove> {
        match self {
            Self::Ready(moves) => moves,
            Self::Fallback(snap) => snap.leaf_delta(prior),
        }
    }
}

/// Deferred drop handle returned by [`DomainCache::try_commit_root_sweep_deferred`]
/// so tearing down a superseded [`DirMemo`] runs after releasing `Mutex<DomainCache>`.
#[derive(Debug, Default)]
pub struct SweepCleanup {
    _old_dirs: Option<DirMemo>,
    /// True iff `SweepCommit::Retry` came from `plan_sweep_skip` (concurrent
    /// feed-absorb / overlay overlap), never from a sibling-sweep `observe_seq`,
    /// `membership_seq`, `instance_id`, or `!scope_held` bounce.
    retry_from_feed_overlap: bool,
}

impl SweepCleanup {
    /// Whether this retry was caused by concurrent feed-absorb / overlay
    /// overlap (`plan_sweep_skip == None`) rather than a sibling sweep or
    /// scope/instance baseline bounce.
    #[must_use]
    pub const fn retry_from_feed_overlap(&self) -> bool {
        self.retry_from_feed_overlap
    }
}

/// One concurrent prefix check recorded on [`RecentOverlays`].
#[derive(Debug, Clone, Copy)]
struct PrefixOverlay {
    prefix_seq: u64,
    /// When the check began observing disk. Sweeps finished strictly earlier
    /// (`out.finished_order < started_at`) suppress this prefix.
    started_at: ObservationOrder,
    /// When the check finished observing disk (`finished_at >= started_at`).
    /// Sweeps whose read interval overlapped `[started_at, finished_at)` keep
    /// their reads and mark `Untrusted` via an overlap loss. Sweeps prepared
    /// at or after `finished_at` ignore this entry.
    finished_at: ObservationOrder,
    /// `DomainCache::mut_seq` captured right before this prefix apply wrote
    /// its own member overlays (equal to `at_mut_seq` for mutation-free prefix
    /// observations so their half-open span `(m, m]` covers zero path overlays).
    /// Only overlays with `start_mut_seq < seq <= at_mut_seq` belong to this
    /// prefix apply; any earlier standalone absorb (`seq <= start_mut_seq`) is
    /// never covered.
    start_mut_seq: u64,
    /// `DomainCache::mut_seq` when this prefix window was recorded (after all
    /// member `absorb_leaf` / `absorb_remove` calls of that prefix apply).
    at_mut_seq: u64,
}

/// Concurrent prefix notes relative to a sweep's `[started_order, finished_order]` interval.
struct RecentPrefixes {
    /// Prefixes observed strictly after the sweep finished reading disk
    /// (`sweep_finished < started_at`): suppressed on commit.
    suppress: std::collections::BTreeSet<PathBuf>,
    /// Independent `(start_mut_seq, at_mut_seq]` spans recorded for each
    /// strictly post-sweep window of each suppressed prefix in [`Self::suppress`].
    suppress_mut_seq: std::collections::HashMap<PathBuf, Vec<(u64, u64)>>,
    /// Prefixes whose observation window overlapped `[sweep_started, sweep_finished]`
    /// (`sweep_started < finished_at && sweep_finished >= started_at`): sweep
    /// keeps its reads and notes `unwatched-look-overlapped-sweep` so guard
    /// currency stays `Untrusted`.
    overlapped: std::collections::BTreeSet<PathBuf>,
}

/// Event loss a sweep commit must record because of concurrent prefix notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepPrefixLoss {
    None,
    ScopeChange,
    ScopeChangeOutOfScope,
    OverlappedLook,
}

/// Source of a concurrent path mutation recorded in [`RecentOverlays::paths`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathOverlayKind {
    /// Governed write-door overlay (`overlay_leaf` / `overlay_remove`), written
    /// to disk under `.meridian/write.lock` before updating the memo.
    WriteDoor,
    /// Feed-absorbed leaf change (`absorb_leaf` / `absorb_remove`), read from
    /// disk at some point that may precede an in-flight floor sweep's read.
    FeedAbsorb,
    /// Same-digest feed echo (`note_concurrent_path`), e.g. `D1 -> D2 -> D1`.
    FeedEcho,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RecentPathOverlay {
    write_door: u64,
    feed_absorb: u64,
    feed_absorb_started: ObservationOrder,
    feed_echo: u64,
    feed_echo_started: ObservationOrder,
}

impl RecentPathOverlay {
    fn max_seq(self) -> u64 {
        self.write_door.max(self.feed_absorb).max(self.feed_echo)
    }

    fn set_kind(&mut self, kind: PathOverlayKind, seq: u64, started_at: ObservationOrder) {
        match kind {
            PathOverlayKind::WriteDoor => self.write_door = seq,
            PathOverlayKind::FeedAbsorb => {
                self.feed_absorb = seq;
                self.feed_absorb_started = started_at;
            }
            PathOverlayKind::FeedEcho => {
                self.feed_echo = seq;
                self.feed_echo_started = started_at;
            }
        }
    }
}

/// What the memo took from the disk itself while sweeps ran, each with the
/// sequence it was taken at and whether it came from a governed write door.
#[derive(Debug, Default)]
struct RecentOverlays {
    paths: std::collections::HashMap<PathBuf, RecentPathOverlay>,
    /// Directories whose whole content was checked against the disk
    /// ([`DomainCache::note_concurrent_prefix_observed_at`]), storing each
    /// observation window independently (never convex-hull merged).
    prefixes: std::collections::HashMap<PathBuf, Vec<PrefixOverlay>>,
    /// Total number of [`PrefixOverlay`] windows stored across [`Self::prefixes`].
    prefix_window_count: usize,
}

impl RecentOverlays {
    fn heap_bytes(&self) -> usize {
        let paths = self
            .paths
            .capacity()
            .saturating_mul(size_of::<(PathBuf, RecentPathOverlay)>())
            .saturating_add(self.paths.keys().map(PathBuf::capacity).sum::<usize>());
        let prefixes = self
            .prefixes
            .capacity()
            .saturating_mul(size_of::<(PathBuf, Vec<PrefixOverlay>)>())
            .saturating_add(
                self.prefixes
                    .iter()
                    .map(|(k, v)| {
                        k.capacity()
                            .saturating_add(v.capacity().saturating_mul(size_of::<PrefixOverlay>()))
                    })
                    .sum::<usize>(),
            );
        paths.saturating_add(prefixes)
    }
}

/// What a sweep's commit leaves alone: [`RecentOverlays`] since it started.
struct Overlaid {
    paths: std::collections::BTreeSet<PathBuf>,
    /// Subset of `paths` with a post-sweep non-`WriteDoor` `FeedAbsorb` or
    /// `FeedEcho` (never exempted by `covered_at`): any digest disagreement
    /// against `out.moved`/`out.vanished` forces `SweepCommit::Retry`.
    digest_check_paths: std::collections::BTreeSet<PathBuf>,
    /// Subset of `paths` with a post-sweep uncovered `FeedAbsorb`: if absent
    /// from both `out.moved` and `out.vanished` (unseen / ABA), forces
    /// `SweepCommit::Retry`.
    unseen_absorb_paths: std::collections::BTreeSet<PathBuf>,
    prefixes: std::collections::BTreeSet<PathBuf>,
}

impl Overlaid {
    fn holds(&self, rel: &Path) -> bool {
        self.paths.contains(rel) || holds_prefix(&self.prefixes, rel)
    }
}

fn holds_prefix(prefixes: &std::collections::BTreeSet<PathBuf>, rel: &Path) -> bool {
    !prefixes.is_empty() && rel.ancestors().any(|dir| prefixes.contains(dir))
}

/// Entry in [`DomainCache::root_to_leaf_seq`]: the monotonic `leaf_seq` at
/// which a root folded, plus any paths already ahead in `self.leaves` when an
/// overlapped [`DomainCache::chain_root`] folded without them.
#[derive(Debug)]
struct RootLeafPoint {
    seq: u64,
    ahead: Vec<PathBuf>,
    ahead_bytes: usize,
}

#[derive(Debug)]
pub struct DomainCache {
    instance_id: u64,
    next_sweep_start_seq: u64,
    committed_sweep_start_seq: u64,
    /// Cross-thread [`ObservationOrder`] of the latest full observation (or
    /// unpatched rebaseline) committed on this memo, used to decide whether an
    /// unlocked floor sweep may yield across an `instance_id` change.
    committed_sweep_order: ObservationOrder,
    observe_seq: u64,
    membership_seq: u64,
    /// `membership_seq` at the last full observation. Behind it, a commit has
    /// moved the membership since, and the memo can lack files its rules admit.
    observed_membership_seq: u64,
    mut_seq: u64,
    evicted_mut_seq: u64,
    /// Monotonic sequence for [`Self::note_concurrent_prefix_observed_at`],
    /// kept separate from `mut_seq` so prefix checks on quiet unwatched
    /// directories never force scope-changing sweeps to retry into `WouldBlock`.
    prefix_seq: u64,
    evicted_prefix_seq: u64,
    /// Monotonic counter of out-of-scope leaf overlays (`set_overlay_leaf` /
    /// `remove_overlay_leaf` refused under `old_scope`) while any unlocked
    /// sweep is active. Ignored by same-scope sweeps; a scope-changing sweep
    /// whose `out_of_scope_seq` advanced commits the new scope whole and notes
    /// a fresh event loss so one same-scope warm sweep absorbs newly admitted
    /// creates and removes without retrying into `WouldBlock`.
    out_of_scope_seq: u64,
    /// Lower bound on `started_order` across all currently active unlocked
    /// sweeps/applies; reset whenever `active_sweeps` transitions from `0` to `1`.
    sweep_window_oldest_order: ObservationOrder,
    active_sweeps: Arc<AtomicUsize>,
    active_floor_sweeps: Arc<AtomicUsize>,
    defer_feed_absorb: Arc<DeferFeedAbsorbState>,
    recent_overlays: RecentOverlays,
    leaves: cow_map::CowMap<PathBuf, LeafSeen>,
    dirs: DirMemo,
    /// Number of leaf paths containing `\n` (`O(1)` gate for `checkpoint::prepare`).
    newline_paths: usize,
    /// Monotonic leaf-mutation sequence, strictly separate from `mut_seq` and
    /// scoped to this `DomainCache` instance.
    leaf_seq: u64,
    /// Highest `leaf_seq` evicted from `leaf_log` (or reset by a bulk update).
    /// Any `since_seq >= leaf_log_floor` has every later leaf mutation present
    /// in `leaf_log`.
    leaf_log_floor: u64,
    /// Bounded monotonic log of leaf-digest mutations `(seq, path)`. Never
    /// drained on read.
    leaf_log: VecDeque<(u64, PathBuf)>,
    /// Incrementally tracked sum of `path.capacity()` across `leaf_log` for
    /// `O(1)` [`Self::heap_bytes`].
    leaf_log_path_bytes: usize,
    /// Exact folded `MerkleRoot` string (served or overlapped [`Self::chain_root`])
    /// → `leaf_seq` and any paths already ahead in `self.leaves` when that root folded.
    root_to_leaf_seq: std::collections::HashMap<String, RootLeafPoint>,
    /// FIFO eviction queue for `root_to_leaf_seq`.
    root_history_order: VecDeque<String>,
    /// The resident tree (merkle-spec §6.1): the interior folds, kept.
    /// Updated by every successful observation's generation delta and by the
    /// own-write overlay; law-2 from birth, serving nothing before the
    /// cutover.
    tree: resident::ResidentTree,
    /// The §6.3 stamp plane's journal binding: the tree instance id and the
    /// journal tip clock every stamp mints against. `None` — the unbound
    /// plane — stamps nothing and answers nothing (every query degrades to
    /// the content-fold compare). Bound by the cache's owner
    /// ([`Self::bind_stamps`]); the write paths below stamp through it.
    stamps: Option<StampSource>,
    /// The served root — the resident fold's memoized law-2 spelling
    /// (merkle-spec §6.8): recomputed only when the tree advances or the
    /// domain version moves — `(domain version, root)`.
    served: Option<(u32, model::MerkleRoot)>,
    /// Shared mirror of the latest folded served root (`served_fold`),
    /// readable without acquiring `Mutex<DomainCache>`. Retained across
    /// interim invalidations so a concurrent reader observes the last
    /// published chain head without parking on the memo lock.
    served_mirror: Arc<std::sync::RwLock<Option<model::MerkleRoot>>>,
    /// The scope (config file and rules) as of the last observation or the
    /// last [`overlay_membership`](Self::overlay_membership) — the overlay's
    /// membership and version law. The overlay never composes against a
    /// fresher config read from disk; a config write applies the commit's
    /// own bytes through `overlay_membership`.
    scope_seen: Option<domain::Scope>,
    /// The own-write overlay's journal (merkle-spec §6.1), from the last
    /// [`mark_overlay_moves`](Self::mark_overlay_moves). `None` when no mark
    /// was made.
    overlay_journal: Option<OverlayJournal>,
    /// The §6.2 timestamp-granularity calibration, probed lazily at the
    /// first observation (the cache's workspace open). `None` = not yet
    /// probed.
    calibration: Option<stable::Calibration>,
    /// The shared feed-generation cell: the event-feed watcher advances it,
    /// the observation path fences byte reads with it, and its loss count
    /// feeds [`Self::guard_currency`].
    feed: stable::FeedGen,
    /// Feed losses absorbed by the last COMPLETED observation — a loss at or
    /// below this count has been re-derived by a full pass.
    acked_losses: u64,
    /// These rows came from a §6.5 checkpoint and NO observation has landed
    /// since ([`checkpoint::restore`] sets it; a completed [`Self::observe`]
    /// clears it).
    ///
    /// The rows are evidence from a previous process, and the §6.4 watcher
    /// that vouches for the event stream started AFTER the gap — so it can
    /// say nothing about what changed while the daemon was down. Until a live
    /// pass re-verifies every member, [`Self::guard_currency`] must answer
    /// UNTRUSTED: a checkpoint that answered a guard-grade question on its own
    /// word would be serving stale as truth, which is the object the §0 ban
    /// targets (merkle-spec §6.5 — "it cannot serve stale by construction").
    restored_unobserved: bool,
    reads: u64,
    listings: u64,
    served_folds: u64,
    watermark_rereads: u64,
    suspect_reads: u64,
    fenced_reads: u64,
    /// Corpus observation passes attempted — one half of the §7(d)
    /// quiet-workspace counter pair (codex gate 10). A quiet workspace after
    /// baseline leaves this unmoved, which is what proves no timer exists.
    sweeps: u64,
    /// Member identities `stat`ed across all sweeps — the pair's other half.
    member_stats: u64,
}

/// The journal [`DomainCache::mark_overlay_moves`] starts (merkle-spec §6.1):
/// the leaf set at the mark, held as what has moved since.
#[derive(Debug)]
struct OverlayJournal {
    /// The served root at the mark.
    since: model::MerkleRoot,
    /// The scope the chain folds under: the memo's at the mark, or the one
    /// the own-write overlay imposed since.
    scope: domain::Scope,
    /// The chain's scope at the mark.
    scope_since: domain::Scope,
    moved: BTreeMap<PathBuf, JournalLeaf>,
}

/// One path that moved since the mark.
#[derive(Debug)]
struct JournalLeaf {
    /// Its leaf on the chain, `None` for a non-member: the leaf at the mark,
    /// until the own-write overlay gives it one.
    chain: Option<[u8; 32]>,
    /// The own-write overlay wrote it; otherwise only the feed or an
    /// observation moved it.
    own: bool,
    /// On the chain until the rules the own-write overlay imposed dropped it.
    left: bool,
}

impl OverlayJournal {
    /// The leaf `rel` has on the chain, under the chain's domain.
    fn chain_leaf(&self, rel: &Path, leaf: &JournalLeaf) -> Option<[u8; 32]> {
        leaf.chain.filter(|_| self.scope.domain.contains(rel))
    }

    fn heap_bytes(&self) -> usize {
        let OverlayJournal {
            since,
            scope: domain::Scope { config: _, domain },
            scope_since:
                domain::Scope {
                    config: _,
                    domain: domain_since,
                },
            moved,
        } = self;
        let nodes = model::allocation::btree_bytes::<PathBuf, JournalLeaf>(moved.len());
        moved
            .keys()
            .fold(nodes, |bytes, rel| bytes.saturating_add(rel.capacity()))
            .saturating_add(since.0.capacity())
            .saturating_add(domain.heap_bytes())
            .saturating_add(domain_since.heap_bytes())
    }
}

/// A scope the own-write overlay moved since the mark
/// ([`DomainCache::overlay_rescope`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayRescope {
    /// The chain's scope at the mark.
    pub before: domain::Scope,
    /// The scope the overlay imposed.
    pub now: domain::Scope,
    /// The members the new rules dropped. What they admit is not known: the
    /// overlay reads no file.
    pub left: Vec<PathBuf>,
}

/// The own-write overlay's journal as read ([`DomainCache::overlay_moves`],
/// merkle-spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayMoves {
    /// The served root when the journal started.
    pub since: model::MerkleRoot,
    /// The chain root now ([`DomainCache::chain_root`]).
    pub root: model::MerkleRoot,
    /// Every path the overlay wrote since, with the leaf it wrote; `None` is
    /// a path that is no longer a member.
    pub moved: BTreeMap<PathBuf, Option<[u8; 32]>>,
    /// The scope [`Self::root`] folds under.
    pub scope: domain::Scope,
}

/// A spelled §5.4 premise token at one scope: the minted `Root`-family token,
/// or lawful absence (§5.6 — a value, not an error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeToken {
    /// The scope holds a node; its fold, spelled under the serving identity.
    Token(model::MerkleRoot),
    /// The scope is a lawful path with no node (§5.6 `absent`).
    Absent,
}

/// Why [`DomainCache::scope_token`] could not answer.
#[derive(Debug)]
pub enum ScopeTokenError {
    /// §7's `scope_unresolved` facts: collision key or kind conflict.
    Unresolved(resident::ScopeRefusal),
    /// No observation has landed — the resident tree has no baseline (the
    /// same caller-order defect [`DomainCache::overlay_leaf`] refuses).
    NoBaseline,
}

/// The journal tip clock a stamp plane mints against: answers the current
/// journal seq (the workspace ring's tip) at the instant of a tree advance.
pub type StampClock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The §6.3 stamp binding: which journal epoch the tree's stamps belong to.
///
/// `instance` is the tree instance id (B-01 epoch identity — ring seq is
/// per-daemon-epoch and rings are idle-reaped, so a seq is meaningful only
/// within one instance). A query under any OTHER instance answers `None` —
/// the degrade the §7 restart/reap row demands. Rebinding after an epoch
/// change keeps old stamp values: max-only stamps from a dead epoch can only
/// read as "touched" against a young chain's tokens — conservatism that
/// heals as the new chain grows, never a false pass.
struct StampSource {
    instance: String,
    clock: StampClock,
}

impl std::fmt::Debug for StampSource {
    /// The clock is an opaque closure; the instance is the whole public truth.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StampSource")
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

/// One remembered leaf: the identity its digest was byte-derived under and
/// the observation watermark of that record. `seen: None` is the deliberate
/// spoil (merkle-spec §6.2 row 1): the entry never trusts, whatever its key.
#[derive(Debug, Clone)]
struct LeafSeen {
    key: StatKey,
    digest: [u8; 32],
    seen: Option<stable::FsStamp>,
}

impl cow_map::HeapCost for LeafSeen {
    fn heap_cost(&self) -> usize {
        0
    }
}

/// How often an observation starts over because the domain config moved under
/// it, before it answers `WouldBlock`.
const SCOPE_ATTEMPTS: usize = 8;

/// Is `scope` still the one on disk? An unreadable config is no.
fn scope_on_disk(root: &WorkspaceRoot, scope: &domain::Scope) -> bool {
    domain::Scope::load(root).is_ok_and(|on_disk| on_disk == *scope)
}

/// Build a [`stable::TrustCtx`] from a cached (or lazily probed) calibration
/// plus a fresh watermark probe on disk. Safe to call completely outside
/// `Mutex<DomainCache>`.
fn trust_context_with(
    root: &WorkspaceRoot,
    calibration: &mut Option<stable::Calibration>,
) -> stable::TrustCtx {
    let dir = stable::meridian_dir(root);
    let cal = calibration.get_or_insert_with(|| stable::calibrate(&dir));
    let granule_ns = match cal {
        stable::Calibration::Measured { granule_ns } => *granule_ns,
        stable::Calibration::Unavailable { .. } => return stable::TrustCtx::untrusted(),
    };
    match stable::watermark(&dir) {
        Ok(w) => stable::TrustCtx {
            granule_ns: Some(granule_ns),
            watermark: Some(w),
        },
        Err(e) => {
            timing::say!(
                "merkle: observation watermark capture failed ({e}) — this pass trusts \
                 no stat identity and spoils its records (merkle-spec 6.2)"
            );
            stable::TrustCtx::untrusted()
        }
    }
}

/// A memo's directory listings as [`DomainCache::kept_listings`] took them,
/// not yet opened for a walk.
#[derive(Debug)]
pub struct KeptListings {
    dirs: DirMemo,
    calibration: Option<stable::Calibration>,
}

impl KeptListings {
    /// Capture the watermark the walk about to start trusts these listings
    /// under. It writes the probe file, and may calibrate, so it is called
    /// with no lock held; a memo that has listed nothing writes nothing.
    #[must_use]
    pub fn open(mut self, root: &WorkspaceRoot) -> Listings {
        if self.dirs.iter().next().is_none() {
            return Listings::none();
        }
        let trust = trust_context_with(root, &mut self.calibration);
        Listings::new(self.dirs, trust)
    }
}

/// Snapshot taken under `Mutex<DomainCache>` in `O(1)` before an unlocked
/// floor sweep (zero disk I/O, zero map cloning under the mutex).
#[derive(Debug)]
pub struct RootSweepPrep {
    instance_id: u64,
    sweep_start_seq: u64,
    started_order: ObservationOrder,
    observe_seq: u64,
    membership_seq: u64,
    mut_seq: u64,
    prefix_seq: u64,
    out_of_scope_seq: u64,
    losses_at_start: u64,
    scope: domain::Scope,
    calibration: Option<stable::Calibration>,
    feed: stable::FeedGen,
    dirs: DirMemo,
    leaves: cow_map::CowMap<PathBuf, LeafSeen>,
    guard: SweepGuard,
}

/// Filesystem walk, stat, and mover-read results produced unlocked by
/// [`RootSweepPrep::run`] for [`DomainCache::commit_root_sweep`].
#[derive(Debug)]
pub struct RootSweepOutput {
    instance_id: u64,
    sweep_start_seq: u64,
    started_order: ObservationOrder,
    finished_order: ObservationOrder,
    observe_seq: u64,
    membership_seq: u64,
    mut_seq: u64,
    prefix_seq: u64,
    out_of_scope_seq: u64,
    losses_at_start: u64,
    scope: domain::Scope,
    calibration: Option<stable::Calibration>,
    fresh_dirs: DirMemo,
    listings: u64,
    member_stats: u64,
    reads: u64,
    watermark_rereads: u64,
    suspect_reads: u64,
    fenced_reads: u64,
    vanished: Vec<PathBuf>,
    moved: Vec<(PathBuf, LeafSeen)>,
    /// The scope on disk after the reads is the one the sweep ran under.
    scope_held: bool,
    guard: SweepGuard,
}

/// Settled, fence-clean member reads completed by a dropped first sweep before
/// its caller left, carried back to [`DomainCache::retain_unobserved_reads`] so
/// the next caller starts where this one stopped instead of re-reading from
/// zero.
#[derive(Debug)]
pub struct PartialSweep {
    instance_id: u64,
    observe_seq: u64,
    membership_seq: u64,
    mut_seq: u64,
    moved: Vec<(PathBuf, LeafSeen)>,
    calibration: Option<stable::Calibration>,
    reads: u64,
    guard: SweepGuard,
}

/// True when `err` is the `ConnectionAborted` carrying [`caller::Gone::Left`].
#[must_use]
pub fn is_caller_left(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ConnectionAborted
        && err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<caller::Gone>())
            == Some(&caller::Gone::Left)
}

impl RootSweepPrep {
    fn diff_identities(
        leaves: &cow_map::CowMap<PathBuf, LeafSeen>,
        identities: Vec<(PathBuf, StatKey)>,
        trust: stable::TrustCtx,
    ) -> (Vec<Mover>, Vec<PathBuf>) {
        let mut movers: Vec<Mover> = Vec::new();
        let mut vanished: Vec<PathBuf> = Vec::new();
        let mut remembered = leaves.iter().peekable();
        for (rel, key) in identities {
            while let Some((prior, _)) = remembered.peek() {
                if **prior == rel || prior.as_path() > rel.as_path() {
                    break;
                }
                vanished.push((*prior).clone());
                remembered.next();
            }
            match remembered.peek() {
                Some((prior, seen)) if **prior == rel => {
                    if !(seen.key == key && trust.trusts(&key, seen.seen)) {
                        movers.push(Mover {
                            rel,
                            key_matched: seen.key == key,
                        });
                    }
                    remembered.next();
                }
                _ => movers.push(Mover {
                    rel,
                    key_matched: false,
                }),
            }
        }
        vanished.extend(remembered.map(|(prior, _)| prior.clone()));
        (movers, vanished)
    }

    /// Run the filesystem walk, member `lstat` pass, and mover reads without
    /// holding `Mutex<DomainCache>`.
    ///
    /// # Errors
    /// I/O failure traversing `root`, statting a member, or reading a moved
    /// member.
    pub fn run(self, root: &WorkspaceRoot) -> io::Result<RootSweepOutput> {
        self.run_retaining(root).map_err(|(err, _)| err)
    }

    /// [`Self::run`], also returning any settled, fence-clean reads completed
    /// before a caller left (`Gone::Left`) so a caller with no committed
    /// baseline can keep them via [`DomainCache::retain_unobserved_reads`].
    ///
    /// # Errors
    /// The same error as [`Self::run`], paired with any partial reads worth
    /// retaining when the caller closed its connection mid-sweep.
    pub fn run_retaining(
        mut self,
        root: &WorkspaceRoot,
    ) -> Result<RootSweepOutput, (io::Error, Option<PartialSweep>)> {
        let trust = trust_context_with(root, &mut self.calibration);
        let (mut rels, _offenders, fresh_dirs, listings) = DomainCache::walk_tree(
            &self.dirs,
            &root.0,
            &self.scope.domain,
            ObserveLaw::Plain,
            trust,
        )
        .map_err(|err| (err, None))?;
        rels.sort();
        let identities =
            member_identities(&root.0, &rels, PARALLEL_STAT_FLOOR).map_err(|err| (err, None))?;
        let member_stats = identities.len() as u64;
        let (movers, vanished) = Self::diff_identities(&self.leaves, identities, trust);

        let (reads_done, refusal) = read_movers(
            root,
            &movers,
            ObserveLaw::Plain,
            &self.feed,
            PARALLEL_READ_FLOOR,
        );
        let reads = (reads_done.len() + usize::from(refusal.is_some())) as u64;
        let mut watermark_rereads = 0u64;
        let mut suspect_reads = 0u64;
        let mut fenced_reads = 0u64;
        let mut moved = Vec::with_capacity(reads_done.len());
        for (idx, read) in reads_done {
            let candidate = &movers[idx];
            if candidate.key_matched {
                watermark_rereads += 1;
            }
            if !read.settled {
                suspect_reads += 1;
            }
            if !read.fence_clean {
                fenced_reads += 1;
            }
            let seen = if read.settled && read.fence_clean {
                trust.record_seen()
            } else {
                None
            };
            moved.push((
                candidate.rel.clone(),
                LeafSeen {
                    key: read.key,
                    digest: read.digest,
                    seen,
                },
            ));
        }
        if let Some(refusal) = refusal {
            let err = plain_refusal(refusal);
            let partial = (is_caller_left(&err) && moved.iter().any(|(_, e)| e.seen.is_some()))
                .then_some(PartialSweep {
                    instance_id: self.instance_id,
                    observe_seq: self.observe_seq,
                    membership_seq: self.membership_seq,
                    mut_seq: self.mut_seq,
                    moved,
                    calibration: self.calibration,
                    reads,
                    guard: self.guard,
                });
            return Err((err, partial));
        }
        let scope_held = scope_on_disk(root, &self.scope);
        let finished_order = ObservationOrder::now();
        Ok(RootSweepOutput {
            instance_id: self.instance_id,
            sweep_start_seq: self.sweep_start_seq,
            started_order: self.started_order,
            finished_order,
            observe_seq: self.observe_seq,
            membership_seq: self.membership_seq,
            mut_seq: self.mut_seq,
            prefix_seq: self.prefix_seq,
            out_of_scope_seq: self.out_of_scope_seq,
            losses_at_start: self.losses_at_start,
            scope: self.scope,
            calibration: self.calibration,
            fresh_dirs,
            listings,
            member_stats,
            reads,
            watermark_rereads,
            suspect_reads,
            fenced_reads,
            vanished,
            moved,
            scope_held,
            guard: self.guard,
        })
    }
}

impl Default for DomainCache {
    fn default() -> Self {
        Self {
            instance_id: NEXT_DOMAIN_CACHE_ID.fetch_add(1, Ordering::Relaxed),
            next_sweep_start_seq: 0,
            committed_sweep_start_seq: 0,
            committed_sweep_order: ObservationOrder::default(),
            observe_seq: 0,
            membership_seq: 0,
            observed_membership_seq: 0,
            mut_seq: 0,
            evicted_mut_seq: 0,
            prefix_seq: 0,
            evicted_prefix_seq: 0,
            out_of_scope_seq: 0,
            sweep_window_oldest_order: ObservationOrder::default(),
            active_sweeps: Arc::new(AtomicUsize::new(0)),
            active_floor_sweeps: Arc::new(AtomicUsize::new(0)),
            defer_feed_absorb: Arc::new(DeferFeedAbsorbState::default()),
            recent_overlays: RecentOverlays::default(),
            leaves: cow_map::CowMap::new(),
            dirs: DirMemo::new(),
            newline_paths: 0,
            leaf_seq: 0,
            leaf_log_floor: 0,
            leaf_log: VecDeque::new(),
            leaf_log_path_bytes: 0,
            root_to_leaf_seq: std::collections::HashMap::new(),
            root_history_order: VecDeque::new(),
            tree: resident::ResidentTree::default(),
            stamps: None,
            served: None,
            served_mirror: Arc::new(std::sync::RwLock::new(None)),
            scope_seen: None,
            overlay_journal: None,
            calibration: None,
            feed: stable::FeedGen::default(),
            acked_losses: 0,
            restored_unobserved: false,
            reads: 0,
            listings: 0,
            served_folds: 0,
            watermark_rereads: 0,
            suspect_reads: 0,
            fenced_reads: 0,
            sweeps: 0,
            member_stats: 0,
        }
    }
}

/// Outcome of [`DomainCache::try_commit_root_sweep`].
#[derive(Debug)]
pub enum SweepCommit {
    /// Committed cleanly (or yielded to a sweep that started strictly later).
    Committed(model::MerkleRoot),
    /// An older sweep, reset, membership change, or >`RECENT_OVERLAY_CAP`
    /// overlays invalidated this sweep's diff baseline. The caller should drop
    /// `Mutex<DomainCache>` and retry the unlocked sweep (or fall back to
    /// [`DomainCache::root`] after bounded retries).
    Retry,
}

impl DomainCache {
    /// Requested heap this memo owns: the leaf and listing memos and the
    /// resident tree (map node storage an upper bound,
    /// [`model::allocation::btree_bytes`]), its stamp source's instance and
    /// clock closure, the cached fold, the observed domain config, an
    /// unavailable calibration's reason and the feed-generation cell. The
    /// clock closure is the memo's alone (the registry builds one per
    /// binding); what it captures is its owner's. A quiescent census: the
    /// caller holds the memo's lock.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn heap_bytes(&self) -> usize {
        let DomainCache {
            instance_id: _,
            next_sweep_start_seq: _,
            committed_sweep_start_seq: _,
            committed_sweep_order: _,
            observe_seq: _,
            membership_seq: _,
            observed_membership_seq: _,
            mut_seq: _,
            evicted_mut_seq: _,
            prefix_seq: _,
            evicted_prefix_seq: _,
            out_of_scope_seq: _,
            sweep_window_oldest_order: _,
            active_sweeps: _,
            active_floor_sweeps: _,
            defer_feed_absorb: _,
            recent_overlays,
            leaves,
            dirs,
            newline_paths: _,
            leaf_seq: _,
            leaf_log_floor: _,
            leaf_log,
            leaf_log_path_bytes,
            root_to_leaf_seq,
            root_history_order,
            tree,
            stamps,
            served,
            served_mirror,
            scope_seen,
            overlay_journal,
            calibration,
            feed,
            acked_losses: _,
            restored_unobserved: _,
            reads: _,
            listings: _,
            served_folds: _,
            watermark_rereads: _,
            suspect_reads: _,
            fenced_reads: _,
            sweeps: _,
            member_stats: _,
        } = self;
        let mut bytes = leaves
            .heap_bytes()
            .saturating_add(dirs.heap_bytes())
            .saturating_add(tree.heap_bytes());
        if let Some(StampSource { instance, clock }) = stamps {
            bytes = bytes
                .saturating_add(instance.capacity())
                .saturating_add(model::allocation::arc_dyn_bytes(&**clock));
        }
        if let Some(stable::Calibration::Unavailable { reason }) = calibration {
            bytes = bytes.saturating_add(reason.capacity());
        }
        if let Some((_, root)) = served {
            bytes = bytes.saturating_add(root.0.capacity());
        }
        bytes = bytes.saturating_add(model::allocation::arc_bytes::<
            std::sync::RwLock<Option<model::MerkleRoot>>,
        >());
        if let Some(root) = served_mirror
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            bytes = bytes.saturating_add(root.0.capacity());
        }
        if let Some(domain::Scope { config: _, domain }) = scope_seen {
            bytes = bytes.saturating_add(domain.heap_bytes());
        }
        if let Some(journal) = overlay_journal {
            bytes = bytes.saturating_add(journal.heap_bytes());
        }
        if leaf_log.capacity() > 0 {
            bytes = bytes
                .saturating_add(
                    leaf_log
                        .capacity()
                        .saturating_mul(size_of::<(u64, PathBuf)>()),
                )
                .saturating_add(*leaf_log_path_bytes);
        }
        bytes = bytes
            .saturating_add(Self::root_history_heap_bytes(
                root_to_leaf_seq,
                root_history_order,
            ))
            .saturating_add(model::allocation::arc_bytes::<AtomicUsize>())
            .saturating_add(recent_overlays.heap_bytes());
        bytes.saturating_add(feed.heap_bytes())
    }

    fn root_history_heap_bytes(
        root_to_leaf_seq: &std::collections::HashMap<String, RootLeafPoint>,
        root_history_order: &VecDeque<String>,
    ) -> usize {
        let mut bytes = 0usize;
        if root_to_leaf_seq.capacity() > 0 {
            let entry_size = size_of::<(String, RootLeafPoint)>();
            bytes = bytes.saturating_add(root_to_leaf_seq.capacity().saturating_mul(entry_size));
            for (root, point) in root_to_leaf_seq {
                bytes = bytes
                    .saturating_add(root.capacity())
                    .saturating_add(point.ahead_bytes);
            }
        }
        if root_history_order.capacity() > 0 {
            bytes = bytes.saturating_add(
                root_history_order
                    .capacity()
                    .saturating_mul(size_of::<String>()),
            );
            for root in root_history_order {
                bytes = bytes.saturating_add(root.capacity());
            }
        }
        bytes
    }

    /// An empty memo — the first [`root`](Self::root) reads every member.
    #[must_use]
    pub fn new() -> DomainCache {
        DomainCache::default()
    }

    /// An empty memo sharing an existing feed-generation cell: the registry
    /// rebuilds a memo through this so the event-feed watcher and the
    /// observation fence ride ONE instrument — the watcher's `advance` /
    /// `note_loss` land on the cell this cache brackets reads with.
    #[must_use]
    pub fn with_feed(feed: stable::FeedGen) -> DomainCache {
        DomainCache {
            feed,
            ..DomainCache::default()
        }
    }

    /// How many domain members this memo has READ (not `stat`ed) for their
    /// bytes, over its whole life.
    ///
    /// The companion of [`fold_count`]: that counts full folds, this counts how
    /// much of the corpus each currency pass actually touched. Per-memo rather
    /// than process-global precisely so an exact-count assertion does not
    /// depend on nothing else folding at the same time.
    #[must_use]
    pub fn leaves_read(&self) -> u64 {
        self.reads
    }

    /// The domain's current [`model::MerkleRoot`], reading only what moved.
    ///
    /// The walk and the `stat`s are live: the member SET is observed now, and
    /// every member's identity is checked now. Vanished members are dropped, so
    /// the memo cannot outlive its corpus.
    ///
    /// The root is the resident fold (merkle-spec §6.8) — value-identical to
    /// [`domain_snapshot`]'s flat build over the same tree state (§4.2.1:
    /// the canonical shape is a pure function of the entry set; the
    /// absorb-path gate holds the two instruments equal).
    ///
    /// # Errors
    /// I/O failure loading the domain config, traversing the root, `stat`ing a
    /// member, or reading a member whose identity moved.
    pub fn root(&mut self, root: &WorkspaceRoot) -> io::Result<model::MerkleRoot> {
        // The root is the tree's fold; the observation's name-keyed rows are
        // not built for it.
        let scope = self.observe_current(root, ObserveLaw::Plain)?;
        Ok(self.served_fold(scope.domain.version()))
    }

    /// [`root`](Self::root) over a tree other writers keep landing in: a
    /// member that vanishes between the walk and its read is a member that
    /// left, and the pass keeps everything else it read. For a caller that
    /// looks again before it acts on the answer.
    ///
    /// # Errors
    /// As [`root`](Self::root), but for a directory or member that is gone.
    pub fn moving_root(&mut self, root: &WorkspaceRoot) -> io::Result<model::MerkleRoot> {
        let scope = self.observe_current(root, ObserveLaw::Moving)?;
        Ok(self.served_fold(scope.domain.version()))
    }

    /// [`moving_root`](Self::moving_root) bounded to at most `max_movers`
    /// changed or vanished members. Checked right after the stat merge and
    /// BEFORE reading or hashing any mover's bytes: returns `Ok(None)` without
    /// modifying the leaf memo when more than `max_movers` members moved.
    ///
    /// # Errors
    /// As [`moving_root`](Self::moving_root).
    pub fn moving_root_bounded(
        &mut self,
        root: &WorkspaceRoot,
        max_movers: usize,
    ) -> io::Result<Option<model::MerkleRoot>> {
        for _ in 0..SCOPE_ATTEMPTS {
            let scope = domain::Scope::load(root)?;
            match self.observe_in_place(
                root,
                &scope,
                ObserveLaw::Moving,
                PARALLEL_READ_FLOOR,
                Some(max_movers),
            ) {
                Ok(_) => return Ok(Some(self.served_fold(scope.domain.version()))),
                Err(ObserveRefusal::ScopeMoved) => {}
                Err(ObserveRefusal::TooManyMovers) => return Ok(None),
                Err(refusal) => return Err(plain_refusal(refusal)),
            }
        }
        Err(plain_refusal(ObserveRefusal::ScopeMoved))
    }

    /// One plain observation under the scope on disk, which it returns. The
    /// scope is loaded before the members are read, so a config edit between
    /// the two would leave the new config's leaf under the old rules: the pass
    /// runs again until the scope on disk is the one it ran under.
    fn observe_current(
        &mut self,
        root: &WorkspaceRoot,
        law: ObserveLaw,
    ) -> io::Result<domain::Scope> {
        for _ in 0..SCOPE_ATTEMPTS {
            let scope = domain::Scope::load(root)?;
            match self.observe_in_place(root, &scope, law, PARALLEL_READ_FLOOR, None) {
                Ok(_) => return Ok(scope),
                Err(ObserveRefusal::ScopeMoved) => {}
                Err(refusal) => return Err(plain_refusal(refusal)),
            }
        }
        Err(plain_refusal(ObserveRefusal::ScopeMoved))
    }

    pub(crate) fn insert_leaf_entry(&mut self, rel: PathBuf, entry: LeafSeen, record_log: bool) {
        let digest = entry.digest;
        let has_nl = rel.as_os_str().as_bytes().contains(&b'\n');
        let prev = self.leaves.insert(rel.clone(), entry);
        if prev.is_none() && has_nl {
            self.newline_paths += 1;
        }
        let digest_moved = prev.is_none_or(|old| old.digest != digest);
        if record_log && digest_moved {
            self.push_leaf_log(rel);
        }
    }

    fn remove_leaf_entry(&mut self, rel: &Path, record_log: bool) {
        if self.leaves.remove(rel).is_some() {
            if rel.as_os_str().as_bytes().contains(&b'\n') {
                self.newline_paths = self.newline_paths.saturating_sub(1);
            }
            if record_log {
                self.push_leaf_log(rel.to_path_buf());
            }
        }
    }

    fn push_leaf_log(&mut self, rel: PathBuf) {
        self.leaf_seq += 1;
        if let Some((last_seq, last_path)) = self.leaf_log.back_mut()
            && *last_path == rel
        {
            *last_seq = self.leaf_seq;
            return;
        }
        if self.leaf_log.len() >= LEAF_LOG_CAP
            && let Some((evicted_seq, evicted_path)) = self.leaf_log.pop_front()
        {
            self.leaf_log_path_bytes = self
                .leaf_log_path_bytes
                .saturating_sub(evicted_path.capacity());
            self.leaf_log_floor = self.leaf_log_floor.max(evicted_seq);
        }
        self.leaf_log_path_bytes = self.leaf_log_path_bytes.saturating_add(rel.capacity());
        self.leaf_log.push_back((self.leaf_seq, rel));
    }

    fn reset_leaf_log(&mut self) {
        self.leaf_seq += 1;
        self.leaf_log.clear();
        self.leaf_log.shrink_to_fit();
        self.leaf_log_path_bytes = 0;
        self.leaf_log_floor = self.leaf_seq;
        self.root_to_leaf_seq.clear();
        self.root_history_order.clear();
    }

    fn record_served_root(&mut self, root: &model::MerkleRoot) {
        self.record_root_point(root, Vec::new());
    }

    fn record_root_point(&mut self, root: &model::MerkleRoot, ahead: Vec<PathBuf>) {
        if ahead.len() > LEAF_LOG_CAP {
            self.root_to_leaf_seq.remove(&root.0);
            return;
        }
        let seq = self.leaf_seq;
        let ahead_bytes = ahead
            .capacity()
            .saturating_mul(size_of::<PathBuf>())
            .saturating_add(ahead.iter().map(PathBuf::capacity).sum());
        let point = RootLeafPoint {
            seq,
            ahead,
            ahead_bytes,
        };
        if let Some(existing) = self.root_to_leaf_seq.get_mut(&root.0) {
            *existing = point;
            return;
        }
        while self.root_to_leaf_seq.len() >= ROOT_HISTORY_CAP {
            let Some(oldest) = self.root_history_order.pop_front() else {
                break;
            };
            self.root_to_leaf_seq.remove(&oldest);
        }
        self.root_history_order.push_back(root.0.clone());
        self.root_to_leaf_seq.insert(root.0.clone(), point);
    }

    /// Snapshot this memo under its mutex in `O(1)` (zero disk I/O, zero
    /// map cloning) so the filesystem walk, member `lstat`s, watermark
    /// capture, and mover reads run unlocked via [`RootSweepPrep::run`] and
    /// land via [`Self::try_commit_root_sweep_deferred`].
    ///
    /// Increments the §7(d) sweep counter at entry so an aborted sweep still
    /// counts, matching [`Self::root`].
    pub fn prepare_root_sweep(
        &mut self,
        _root: &WorkspaceRoot,
        scope: domain::Scope,
    ) -> RootSweepPrep {
        self.sweeps += 1;
        self.next_sweep_start_seq += 1;
        let sweep_start_seq = self.next_sweep_start_seq;
        let started_order = ObservationOrder::now();
        if self.active_sweeps.load(Ordering::Acquire) == 0 {
            self.clear_idle_overlay_tracking();
            self.sweep_window_oldest_order = started_order;
        }
        self.active_sweeps.fetch_add(1, Ordering::AcqRel);
        self.active_floor_sweeps.fetch_add(1, Ordering::AcqRel);
        let guard = SweepGuard {
            active: Arc::clone(&self.active_sweeps),
            floor: Some(Arc::clone(&self.active_floor_sweeps)),
        };
        let losses_at_start = self.feed.losses();
        let calibration = self.calibration.clone();
        let dirs = self.dirs.clone();
        let leaves = self.leaves.clone();
        RootSweepPrep {
            instance_id: self.instance_id,
            sweep_start_seq,
            started_order,
            observe_seq: self.observe_seq,
            membership_seq: self.membership_seq,
            mut_seq: self.mut_seq,
            prefix_seq: self.prefix_seq,
            out_of_scope_seq: self.out_of_scope_seq,
            losses_at_start,
            scope,
            calibration,
            feed: self.feed.clone(),
            dirs,
            leaves,
            guard,
        }
    }

    fn release_sweep_guard(&mut self, guard: SweepGuard) {
        drop(guard);
        if self.active_sweeps.load(Ordering::Acquire) == 0 {
            self.clear_idle_overlay_tracking();
        }
    }

    /// Arm concurrent-overlay tracking before dropping `Mutex<DomainCache>` for
    /// an unlocked `feed::apply` disk-read phase. `O(1)`, zero disk I/O.
    pub fn begin_unlocked_apply(&mut self) -> UnlockedApplySnap {
        let started_order = ObservationOrder::now();
        if self.active_sweeps.load(Ordering::Acquire) == 0 {
            self.clear_idle_overlay_tracking();
            self.sweep_window_oldest_order = started_order;
        }
        self.active_sweeps.fetch_add(1, Ordering::AcqRel);
        UnlockedApplySnap {
            instance_id: self.instance_id,
            next_sweep_start_seq: self.next_sweep_start_seq,
            observe_seq: self.observe_seq,
            membership_seq: self.membership_seq,
            mut_seq: self.mut_seq,
            prefix_seq: self.prefix_seq,
            started_order,
            guard: SweepGuard {
                active: Arc::clone(&self.active_sweeps),
                floor: None,
            },
        }
    }

    /// Inspect what mutated on this memo since `snap` was captured and release
    /// the unlocked-apply guard under `Mutex<DomainCache>`.
    pub fn finish_unlocked_apply(&mut self, snap: UnlockedApplySnap) -> UnlockedApplyDiff {
        self.finish_unlocked_apply_inner(snap, false)
    }

    /// Inspect what mutated on this memo since `snap` was captured for an
    /// off-lock `Pending::Paths` / `Pending::Updates` apply, also invalidating
    /// if a newer unlocked floor sweep started (`next_sweep_start_seq` moved)
    /// while this apply was off-lock so pre-sweep reads never land in
    /// `recent_overlays` ahead of that newer sweep.
    pub fn finish_unlocked_paths_apply(&mut self, snap: UnlockedApplySnap) -> UnlockedApplyDiff {
        self.finish_unlocked_apply_inner(snap, true)
    }

    fn finish_unlocked_apply_inner(
        &mut self,
        snap: UnlockedApplySnap,
        invalidate_on_newer_sweep: bool,
    ) -> UnlockedApplyDiff {
        if self.instance_id != snap.instance_id
            || self.observe_seq != snap.observe_seq
            || self.membership_seq != snap.membership_seq
            || (invalidate_on_newer_sweep && self.next_sweep_start_seq != snap.next_sweep_start_seq)
        {
            let membership_changed = self.membership_seq != snap.membership_seq;
            self.release_sweep_guard(snap.guard);
            return UnlockedApplyDiff::Invalidated { membership_changed };
        }
        if self.mut_seq == snap.mut_seq && self.prefix_seq == snap.prefix_seq {
            self.release_sweep_guard(snap.guard);
            return UnlockedApplyDiff::Clean;
        }
        let overlaid = self.recent_overlays_since(
            snap.mut_seq,
            snap.prefix_seq,
            snap.started_order,
            ObservationOrder::now(),
        );
        self.release_sweep_guard(snap.guard);
        match overlaid {
            Some((overlaid, overlapped))
                if overlaid.prefixes.is_empty() && overlapped.is_empty() =>
            {
                UnlockedApplyDiff::ConcurrentPaths(overlaid.paths)
            }
            _ => UnlockedApplyDiff::Invalidated {
                membership_changed: false,
            },
        }
    }

    /// Whether any unlocked floor sweep or unlocked feed apply is still active
    /// on this memo.
    #[must_use]
    pub fn has_active_unlocked_ops(&self) -> bool {
        self.active_sweeps.load(Ordering::Acquire) > 0
    }

    /// Whether this memo's resident tree holds any §4.4 collision keys.
    #[must_use]
    pub fn has_collisions(&self) -> bool {
        self.tree.has_collisions()
    }

    /// Preserve a leaf state overlaid concurrently by a write door onto a
    /// freshly rebuilt `DomainCache` before swapping it in (and before
    /// [`Self::adopt_overlay_journal`]), without mutating the overlay journal.
    pub fn preserve_concurrent_leaf(&mut self, rel: &Path, digest: Option<[u8; 32]>) {
        match digest {
            Some(digest) => {
                let _ = self.set_overlay_leaf(
                    rel,
                    digest,
                    PathOverlayKind::FeedAbsorb,
                    ObservationOrder::ZERO,
                );
            }
            None => {
                let _ = self.remove_overlay_leaf(
                    rel,
                    PathOverlayKind::FeedAbsorb,
                    ObservationOrder::ZERO,
                );
            }
        }
    }

    /// Keep the settled, fence-clean member reads from a dropped first sweep
    /// so the next caller starts where this one stopped instead of re-reading
    /// the corpus from zero. Never publishes a baseline (`scope_seen` stays
    /// `None`) and discards `partial.moved` if a baseline has already landed,
    /// another unlocked sweep is concurrently in flight, or any of
    /// `(instance_id, observe_seq, membership_seq, mut_seq)` advanced since
    /// the sweep started (e.g., `invalidate_for_reobserve` or
    /// `note_concurrent_membership`).
    pub fn retain_unobserved_reads(&mut self, mut partial: PartialSweep) {
        self.reads += partial.reads;
        if self.calibration.is_none()
            && let Some(cal) = partial.calibration.take()
        {
            self.calibration = Some(cal);
        }
        if self.scope_seen.is_none()
            && self.active_sweeps.load(Ordering::Acquire) == 1
            && self.instance_id == partial.instance_id
            && self.observe_seq == partial.observe_seq
            && self.membership_seq == partial.membership_seq
            && self.mut_seq == partial.mut_seq
        {
            self.retain_partial_leaves(partial.moved);
        }
        self.release_sweep_guard(partial.guard);
    }

    fn retain_partial_leaves(&mut self, moved: Vec<(PathBuf, LeafSeen)>) {
        for (rel, entry) in moved {
            if entry.seen.is_none() {
                continue;
            }
            self.insert_leaf_entry(rel, entry, false);
        }
    }

    fn index_retained_leaves(&mut self, stamp_seq: Option<u64>, skip: Option<&Overlaid>) -> bool {
        let mut advanced = false;
        for (rel, entry) in self.leaves.iter() {
            if skip.is_some_and(|s| s.holds(rel)) {
                continue;
            }
            let set = self.tree.set_leaf(rel, entry.digest);
            if set && let Some(seq) = stamp_seq {
                self.tree.stamp_chain(rel, seq);
            }
            advanced |= set;
        }
        advanced
    }

    /// Attempt to commit an unlocked [`RootSweepOutput`] back into this memo
    /// under its mutex, returning any replaced [`DirMemo`] inside
    /// [`SweepCleanup`] so the caller drops it after releasing the mutex.
    ///
    /// # Errors
    /// I/O failure only if `overlay_root` unexpectedly lacks a baseline.
    pub fn try_commit_root_sweep_deferred(
        &mut self,
        mut out: RootSweepOutput,
    ) -> io::Result<(SweepCommit, SweepCleanup)> {
        self.listings += out.listings;
        self.member_stats += out.member_stats;
        self.reads += out.reads;
        self.watermark_rereads += out.watermark_rereads;
        self.suspect_reads += out.suspect_reads;
        self.fenced_reads += out.fenced_reads;
        if self.calibration.is_none()
            && let Some(cal) = out.calibration.take()
        {
            self.calibration = Some(cal);
        }

        // Yield only when a full observation that STARTED strictly after this
        // sweep started has already committed (guaranteeing strictly fresher
        // disk truth and `acked_losses >= out.losses_at_start`), or a fresh
        // re-baselined instance whose observation started strictly after this
        // sweep started and absorbed at least `out.losses_at_start` replaced
        // this memo after we released the lock.
        // Not when a commit's config moved the membership since: the memo can
        // then lack files its rules admit.
        if (self.instance_id == out.instance_id
            && self.membership_seq == out.membership_seq
            && self.committed_sweep_start_seq > out.sweep_start_seq
            && self.acked_losses >= out.losses_at_start
            || self.instance_id != out.instance_id
                && self.membership_seq == self.observed_membership_seq
                && !self.restored_unobserved
                && self.committed_sweep_order > out.started_order
                && self.acked_losses >= out.losses_at_start)
            && self.scope_seen.is_some()
        {
            let cleanup = SweepCleanup {
                _old_dirs: Some(out.fresh_dirs),
                retry_from_feed_overlap: false,
            };
            self.release_sweep_guard(out.guard);
            return self
                .overlay_root()
                .map(|root| (SweepCommit::Committed(root), cleanup));
        }

        // If an OLDER sweep committed while we were unlocked (mutating
        // `self.leaves` out from under our diff baseline), or a reset /
        // membership change landed, or the sweep's scope is no longer the
        // disk's, ask the caller to retry unlocked.
        if !out.scope_held
            || self.instance_id != out.instance_id
            || self.observe_seq != out.observe_seq
            || self.membership_seq != out.membership_seq
        {
            let cleanup = SweepCleanup {
                _old_dirs: Some(out.fresh_dirs),
                retry_from_feed_overlap: false,
            };
            self.release_sweep_guard(out.guard);
            return Ok((SweepCommit::Retry, cleanup));
        }

        let Some((skip, overlapped, prefix_loss)) = self.plan_sweep_skip(&out) else {
            let cleanup = SweepCleanup {
                _old_dirs: Some(out.fresh_dirs),
                retry_from_feed_overlap: true,
            };
            self.release_sweep_guard(out.guard);
            return Ok((SweepCommit::Retry, cleanup));
        };

        if let Some(skip) = &skip {
            Self::strip_overlay_dir_ancestors(&mut out.fresh_dirs, skip);
        }
        if !overlapped.is_empty() {
            Self::strip_dir_prefixes(&mut out.fresh_dirs, &overlapped);
        }

        let advanced = self.apply_sweep_leaves(&out.vanished, out.moved, skip.as_ref());
        if advanced {
            self.served = None;
        }
        let old_dirs = std::mem::replace(&mut self.dirs, out.fresh_dirs);
        let version = out.scope.domain.version();
        if self.scope_seen.as_ref() != Some(&out.scope) {
            self.served = None;
        }
        self.scope_seen = Some(out.scope);
        self.acked_losses = self.acked_losses.max(out.losses_at_start);
        match prefix_loss {
            SweepPrefixLoss::None => {}
            SweepPrefixLoss::ScopeChange => {
                self.feed.note_loss("scope-change-sweep-concurrent-prefix");
            }
            SweepPrefixLoss::ScopeChangeOutOfScope => {
                self.feed
                    .note_loss("scope-change-sweep-concurrent-out-of-scope");
            }
            SweepPrefixLoss::OverlappedLook => {
                self.feed.note_loss("unwatched-look-overlapped-sweep");
            }
        }
        self.restored_unobserved = false;
        let root = self.finalize_sweep_commit(
            out.guard,
            out.sweep_start_seq,
            out.started_order,
            prefix_loss,
            version,
        );
        Ok((
            SweepCommit::Committed(root),
            SweepCleanup {
                _old_dirs: Some(old_dirs),
                retry_from_feed_overlap: false,
            },
        ))
    }

    fn finalize_sweep_commit(
        &mut self,
        guard: SweepGuard,
        sweep_start_seq: u64,
        started_order: ObservationOrder,
        prefix_loss: SweepPrefixLoss,
        version: u32,
    ) -> model::MerkleRoot {
        self.observe_seq += 1;
        self.observed_membership_seq = self.membership_seq;
        self.mut_seq += 1;
        self.release_sweep_guard(guard);
        if prefix_loss == SweepPrefixLoss::None {
            self.committed_sweep_start_seq = self.committed_sweep_start_seq.max(sweep_start_seq);
            self.committed_sweep_order = self.committed_sweep_order.max(started_order);
            self.served_fold(version)
        } else {
            // An unverified commit (scope-change concurrent prefix, overlapped
            // look, or overlapped feed-absorb) must neither publish into
            // `served`/`served_mirror` (fast-path named reads) nor advance
            // `committed_sweep_*` so sibling sweeps cannot yield to it.
            self.served = None;
            *self
                .served_mirror
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
            model::RootVersion::law2(version).token(self.tree.fingerprint())
        }
    }

    fn apply_sweep_leaves(
        &mut self,
        vanished: &[PathBuf],
        moved: Vec<(PathBuf, LeafSeen)>,
        skip: Option<&Overlaid>,
    ) -> bool {
        let had_retained = self.scope_seen.is_none() && !self.leaves.is_empty();
        let bulk = had_retained || vanished.len().saturating_add(moved.len()) > LEAF_LOG_CAP;
        let record_log = !bulk;
        let mut advanced = false;
        let stamp_seq = self.stamps.as_ref().map(|s| (s.clock)() + 1);
        for rel in vanished {
            if skip.is_some_and(|s| s.holds(rel)) {
                continue;
            }
            self.journal_foreign_move(rel, None);
            let removed = self.tree.remove_leaf(rel);
            if removed && let Some(seq) = stamp_seq {
                self.tree.stamp_chain(rel, seq);
            }
            advanced |= removed;
            self.remove_leaf_entry(rel, record_log);
        }
        for (rel, entry) in moved {
            if skip.is_some_and(|s| s.holds(&rel)) {
                continue;
            }
            self.journal_foreign_move(&rel, Some(entry.digest));
            let set = self.tree.set_leaf(&rel, entry.digest);
            if set && let Some(seq) = stamp_seq {
                self.tree.stamp_chain(&rel, seq);
            }
            advanced |= set;
            self.insert_leaf_entry(rel, entry, record_log);
        }
        if had_retained {
            advanced |= self.index_retained_leaves(stamp_seq, skip);
        }
        if bulk {
            self.reset_leaf_log();
        }
        advanced
    }

    /// Attempt to commit an unlocked [`RootSweepOutput`] back into this memo
    /// under its mutex without performing a locked fallback walk.
    ///
    /// # Errors
    /// I/O failure only if `overlay_root` unexpectedly lacks a baseline.
    pub fn try_commit_root_sweep(&mut self, out: RootSweepOutput) -> io::Result<SweepCommit> {
        let (commit, _cleanup) = self.try_commit_root_sweep_deferred(out)?;
        Ok(commit)
    }

    /// Commit an unlocked [`RootSweepOutput`] back into this memo under its
    /// mutex, falling back to locked [`Self::root`] if the sweep's baseline
    /// was invalidated.
    ///
    /// # Errors
    /// I/O failure on fallback [`Self::root`].
    pub fn commit_root_sweep(
        &mut self,
        root: &WorkspaceRoot,
        out: RootSweepOutput,
    ) -> io::Result<model::MerkleRoot> {
        match self.try_commit_root_sweep(out)? {
            SweepCommit::Committed(root) => Ok(root),
            SweepCommit::Retry => self.root(root),
        }
    }

    fn strip_dir_prefixes(dirs: &mut DirMemo, prefixes: &std::collections::BTreeSet<PathBuf>) {
        for prefix in prefixes {
            let under: Vec<PathBuf> = dirs
                .range_from(prefix.as_path())
                .map(|(dir, _)| dir)
                .take_while(|dir| dir.starts_with(prefix))
                .cloned()
                .collect();
            for dir in under {
                dirs.remove(dir.as_path());
            }
            let mut parent = prefix.parent();
            while let Some(dir) = parent {
                dirs.remove(dir);
                if dir.as_os_str().is_empty() {
                    break;
                }
                parent = dir.parent();
            }
        }
    }

    fn strip_overlay_dir_ancestors(dirs: &mut DirMemo, skip: &Overlaid) {
        Self::strip_dir_prefixes(dirs, &skip.prefixes);
        for rel in &skip.paths {
            let mut parent = rel.parent();
            while let Some(dir) = parent {
                dirs.remove(dir);
                if dir.as_os_str().is_empty() {
                    break;
                }
                parent = dir.parent();
            }
        }
    }

    /// Record that `rel` was observed or touched on disk while an unlocked
    /// floor sweep is in flight (even if its digest matches the memo's current
    /// leaf — e.g. a `D1 -> D2 -> D1` round-trip drained by `feed::apply`), so
    /// the in-flight sweep never commits a stale intermediate observation.
    /// No-op with zero allocation when no unlocked sweep is active.
    pub fn note_concurrent_path(&mut self, rel: &Path) {
        self.note_concurrent_path_at(rel, ObservationOrder::ZERO);
    }

    /// Like [`Self::note_concurrent_path`], tagging the echo with the
    /// pre-read [`ObservationOrder`] of the feed apply that observed disk.
    pub fn note_concurrent_path_at(&mut self, rel: &Path, started_at: ObservationOrder) {
        if self.scope_seen.is_some() && self.active_sweeps.load(Ordering::Acquire) > 0 {
            self.record_overlay_path(rel, PathOverlayKind::FeedEcho, started_at);
        }
    }

    /// Whether an unlocked floor sweep or unlocked feed apply is running
    /// against this memo.
    #[must_use]
    pub fn sweep_in_flight(&self) -> bool {
        self.active_sweeps.load(Ordering::Acquire) > 0
    }

    /// Whether an unlocked floor sweep (`prepare_root_sweep`) is running
    /// against this memo (excludes ordinary unlocked feed applies).
    #[must_use]
    pub fn floor_sweep_in_flight(&self) -> bool {
        self.active_floor_sweeps.load(Ordering::Acquire) > 0
    }

    /// Arm deferral of concurrent unlocked `FeedAbsorb` mutations for the
    /// duration of a retrying unlocked floor sweep (`attempt >= 1`), keeping
    /// `Mutex<DomainCache>` unlocked while guaranteeing convergence within two
    /// sweeps under steady external write load.
    #[must_use]
    pub fn begin_defer_feed_absorb(&self) -> DeferFeedAbsorbGuard {
        let mut count = self
            .defer_feed_absorb
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *count += 1;
        self.defer_feed_absorb
            .count
            .store(*count, Ordering::Release);
        drop(count);
        DeferFeedAbsorbGuard(Arc::clone(&self.defer_feed_absorb))
    }

    /// Whether a retrying unlocked floor sweep is currently deferring
    /// concurrent `FeedAbsorb` commits on this memo.
    #[must_use]
    pub fn defer_feed_absorb(&self) -> bool {
        self.defer_feed_absorb.count.load(Ordering::Acquire) > 0
    }

    /// Clone a lock-free waiter handle that wakes when active
    /// [`DeferFeedAbsorbGuard`]s drop.
    #[must_use]
    pub fn defer_feed_absorb_waiter(&self) -> DeferFeedAbsorbWaiter {
        DeferFeedAbsorbWaiter(Arc::clone(&self.defer_feed_absorb))
    }

    /// Record that everything under `prefix` has been checked against the disk
    /// while an unlocked floor sweep is in flight, under the memo lock.
    /// Equivalent to [`Self::note_concurrent_prefix_window`] stamped now.
    pub fn note_concurrent_prefix(&mut self, prefix: &Path) {
        let now = ObservationOrder::now();
        self.note_concurrent_prefix_window(prefix, now, now);
    }

    /// Record an instantaneous prefix observation stamped at `observed_at`.
    /// Equivalent to `note_concurrent_prefix_window(prefix, observed_at, observed_at)`.
    pub fn note_concurrent_prefix_observed_at(
        &mut self,
        prefix: &Path,
        observed_at: ObservationOrder,
    ) {
        self.note_concurrent_prefix_window(prefix, observed_at, observed_at);
    }

    /// Record that everything under `prefix` was observed on disk across
    /// `[started_at, finished_at]` while an unlocked floor sweep is in flight,
    /// judged against the sweep's full read interval `[started_order, finished_order]`:
    /// - Sweeps that finished strictly earlier (`finished_order < started_at`)
    ///   suppress `prefix` on commit.
    /// - Sweeps that started at or after `finished_at` (`started_order >= finished_at`)
    ///   ignore this note and commit `Trusted`.
    /// - Overlapping sweeps (`started_order < finished_at && finished_order >= started_at`)
    ///   keep their reads (never dropping newer writes the check missed) and note
    ///   `unwatched-look-overlapped-sweep` so guard currency stays `Untrusted`.
    ///
    /// Called only after the accompanying take lands whole. No-op when no
    /// unlocked sweep is active, on a memo with no observation, or when
    /// `finished_at` does not extend past the oldest active unlocked sweep.
    pub fn note_concurrent_prefix_window(
        &mut self,
        prefix: &Path,
        started_at: ObservationOrder,
        finished_at: ObservationOrder,
    ) {
        let mut_seq = self.mut_seq;
        self.note_concurrent_prefix_window_since(prefix, started_at, finished_at, mut_seq);
    }

    /// Like [`Self::note_concurrent_prefix_window`], bounding the covered
    /// overlay sequence span to `(start_mut_seq, self.mut_seq]` so earlier
    /// standalone `FeedAbsorb` mutations (`seq <= start_mut_seq`) are never
    /// retroactively covered by a later post-sweep prefix apply.
    pub fn note_concurrent_prefix_window_since(
        &mut self,
        prefix: &Path,
        started_at: ObservationOrder,
        finished_at: ObservationOrder,
        start_mut_seq: u64,
    ) {
        let finished_at = finished_at.max(started_at);
        if !self.sweep_in_flight()
            || self.scope_seen.is_none()
            || finished_at <= self.sweep_window_oldest_order
        {
            return;
        }
        if let Some(windows) = self.recent_overlays.prefixes.get(prefix)
            && let Some(last) = windows.last()
            && last.started_at == started_at
            && last.finished_at == finished_at
            && last.start_mut_seq == start_mut_seq
            && last.at_mut_seq == self.mut_seq
        {
            return;
        }
        if self.recent_overlays.prefix_window_count >= RECENT_OVERLAY_CAP {
            self.recent_overlays.prefixes.clear();
            self.recent_overlays.prefix_window_count = 0;
            self.evicted_prefix_seq = self.prefix_seq;
        }
        self.prefix_seq += 1;
        self.recent_overlays
            .prefixes
            .entry(prefix.to_path_buf())
            .or_default()
            .push(PrefixOverlay {
                prefix_seq: self.prefix_seq,
                started_at,
                finished_at,
                start_mut_seq,
                at_mut_seq: self.mut_seq,
            });
        self.recent_overlays.prefix_window_count += 1;
    }

    /// Record that the domain config was touched while an unlocked floor sweep
    /// is in flight (even if the config echoed back to the current digest), so
    /// any in-flight sweep that loaded an intermediate domain retries cleanly.
    pub fn note_concurrent_membership(&mut self) {
        if self.active_sweeps.load(Ordering::Acquire) > 0 {
            self.membership_seq += 1;
            self.mut_seq += 1;
        }
    }

    /// Sequence triple `(observe_seq, membership_seq, mut_seq)` used to detect
    /// concurrent memo mutations across a temporary lock release (e.g., a
    /// durability barrier during a multi-file commit).
    #[must_use]
    pub const fn mutation_seqs(&self) -> (u64, u64, u64) {
        (self.observe_seq, self.membership_seq, self.mut_seq)
    }

    /// Invalidate cached scope, served root, mirror, leaf log, and overlay
    /// journal in O(paths) under `Mutex<DomainCache>` (zero disk I/O),
    /// removing candidate `paths` from `leaves`/`tree` (advancing `stamps`)
    /// and stripping their ancestor entries from `dirs` while bumping
    /// `observe_seq`, `membership_seq`, and `mut_seq` so no in-flight unlocked
    /// sweep or unlocked feed apply can commit transient pre-rollback state.
    /// The next observer re-baselines off-lock via [`Self::prepare_root_sweep`].
    pub fn invalidate_for_reobserve(&mut self, paths: &[&Path]) {
        self.scope_seen = None;
        self.served = None;
        *self
            .served_mirror
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.overlay_journal = None;
        self.reset_leaf_log();
        self.observe_seq += 1;
        self.membership_seq += 1;
        self.mut_seq += 1;
        self.feed.note_loss("write-door-commit-rollback");
        for &rel in paths {
            self.stamp_advance(rel);
            self.remove_leaf_entry(rel, false);
            self.tree.remove_leaf(rel);
            let mut parent = rel.parent();
            while let Some(dir) = parent {
                self.dirs.remove(dir);
                if dir.as_os_str().is_empty() {
                    break;
                }
                parent = dir.parent();
            }
        }
    }

    fn clear_idle_overlay_tracking(&mut self) {
        if self.recent_overlays.heap_bytes() > 0 {
            self.recent_overlays = RecentOverlays::default();
            self.evicted_mut_seq = self.mut_seq;
            self.evicted_prefix_seq = self.prefix_seq;
        }
    }

    fn record_overlay_path(
        &mut self,
        rel: &Path,
        kind: PathOverlayKind,
        started_at: ObservationOrder,
    ) {
        self.mut_seq += 1;
        if self.active_sweeps.load(Ordering::Acquire) > 0 {
            if let Some(entry) = self.recent_overlays.paths.get_mut(rel) {
                entry.set_kind(kind, self.mut_seq, started_at);
            } else {
                if self.recent_overlays.paths.len() >= RECENT_OVERLAY_CAP {
                    // Evict the oldest half by sequence number so freshly started
                    // overlapping sweeps keep their full skip set and never suffer
                    // a synchronized cliff invalidation.
                    let mut seqs: Vec<u64> = self
                        .recent_overlays
                        .paths
                        .values()
                        .map(|e| e.max_seq())
                        .collect();
                    let mid = seqs.len() / 2;
                    let (_, &mut cutoff, _) = seqs.select_nth_unstable(mid);
                    self.recent_overlays
                        .paths
                        .retain(|_, entry| entry.max_seq() > cutoff);
                    self.evicted_mut_seq = self.evicted_mut_seq.max(cutoff);
                }
                let mut entry = RecentPathOverlay::default();
                entry.set_kind(kind, self.mut_seq, started_at);
                self.recent_overlays.paths.insert(rel.to_path_buf(), entry);
            }
        } else {
            self.clear_idle_overlay_tracking();
            self.evicted_mut_seq = self.mut_seq;
        }
    }

    fn recent_prefixes_since(
        &self,
        since_prefix: u64,
        sweep_started: ObservationOrder,
        sweep_finished: ObservationOrder,
    ) -> Option<RecentPrefixes> {
        if since_prefix < self.evicted_prefix_seq {
            return None;
        }
        let mut suppress = std::collections::BTreeSet::new();
        let mut suppress_mut_seq: std::collections::HashMap<PathBuf, Vec<(u64, u64)>> =
            std::collections::HashMap::new();
        let mut overlapped = std::collections::BTreeSet::new();
        for (path, windows) in &self.recent_overlays.prefixes {
            for entry in windows {
                if entry.prefix_seq <= since_prefix || entry.finished_at <= sweep_started {
                    continue;
                }
                if sweep_finished < entry.started_at {
                    suppress.insert(path.clone());
                    suppress_mut_seq
                        .entry(path.clone())
                        .or_default()
                        .push((entry.start_mut_seq, entry.at_mut_seq));
                } else {
                    overlapped.insert(path.clone());
                }
            }
        }
        Some(RecentPrefixes {
            suppress,
            suppress_mut_seq,
            overlapped,
        })
    }

    fn recent_overlays_since(
        &self,
        since_mut: u64,
        since_prefix: u64,
        sweep_started: ObservationOrder,
        sweep_finished: ObservationOrder,
    ) -> Option<(Overlaid, std::collections::BTreeSet<PathBuf>)> {
        if since_mut < self.evicted_mut_seq {
            return None;
        }
        let recent = self.recent_prefixes_since(since_prefix, sweep_started, sweep_finished)?;
        let mut paths = std::collections::BTreeSet::new();
        let mut digest_check_paths = std::collections::BTreeSet::new();
        let mut unseen_absorb_paths = std::collections::BTreeSet::new();
        for (path, entry) in &self.recent_overlays.paths {
            if entry.max_seq() <= since_mut {
                continue;
            }
            paths.insert(path.clone());
            let write_door_wins =
                entry.write_door > since_mut && entry.write_door >= entry.feed_absorb;
            if write_door_wins {
                // Governed write-door overlay after sweep start wins (even if a
                // same-digest feed echo of that write later landed).
                continue;
            }
            let covered_at = |seq: u64| -> bool {
                !recent.suppress_mut_seq.is_empty()
                    && path.ancestors().any(|dir| {
                        recent.suppress_mut_seq.get(dir).is_some_and(|spans| {
                            spans
                                .iter()
                                .any(|&(start_seq, at_seq)| seq > start_seq && seq <= at_seq)
                        })
                    })
            };
            let absorb_overlapped =
                entry.feed_absorb > since_mut && sweep_finished >= entry.feed_absorb_started;
            let echo_overlapped =
                entry.feed_echo > since_mut && sweep_finished >= entry.feed_echo_started;
            let has_uncovered_absorb = absorb_overlapped && !covered_at(entry.feed_absorb);
            let has_uncovered_echo = echo_overlapped && !covered_at(entry.feed_echo);
            if has_uncovered_absorb || has_uncovered_echo {
                // Evaluate feed_absorb and feed_echo independently so a
                // strictly post-sweep prefix-covered absorb never masks an
                // earlier standalone absorb (seq <= start_mut_seq) or a later
                // post-prefix echo (seq > at_mut_seq).
                digest_check_paths.insert(path.clone());
            }
            if has_uncovered_absorb {
                unseen_absorb_paths.insert(path.clone());
            }
        }
        Some((
            Overlaid {
                paths,
                digest_check_paths,
                unseen_absorb_paths,
                prefixes: recent.suppress,
            },
            recent.overlapped,
        ))
    }

    /// Whether `out` (a same-scope floor sweep) and `self.leaves` (after any
    /// overlapping unwatched look applied into this memo) observed the exact
    /// same leaf set and digests under every prefix in `overlapped`.
    ///
    /// When true, neither the sweep nor the overlapping look saw any phantom
    /// file, missing file, or differing digest under those prefixes, so the
    /// sweep can commit `Trusted` without noting
    /// `unwatched-look-overlapped-sweep` (while still stripping `out.fresh_dirs`
    /// under `overlapped`).
    fn overlapped_prefixes_agree(
        &self,
        out: &RootSweepOutput,
        overlaid: &Overlaid,
        overlapped: &std::collections::BTreeSet<PathBuf>,
    ) -> bool {
        if overlapped.is_empty() {
            return true;
        }
        let under_overlapped = |p: &Path| overlapped.iter().any(|prefix| p.starts_with(prefix));

        let mut vanished_under: std::collections::HashSet<&Path> = std::collections::HashSet::new();
        for rel in &out.vanished {
            if under_overlapped(rel) {
                if self.leaves.get(rel).is_some() {
                    return false;
                }
                vanished_under.insert(rel.as_path());
            }
        }

        let mut moved_under: std::collections::HashMap<&Path, [u8; 32]> =
            std::collections::HashMap::new();
        for (rel, entry) in &out.moved {
            if under_overlapped(rel) {
                if self.leaves.get(rel).map(|l| l.digest) != Some(entry.digest) {
                    return false;
                }
                moved_under.insert(rel.as_path(), entry.digest);
            }
        }

        for rel in &overlaid.paths {
            if !under_overlapped(rel) {
                continue;
            }
            match self.leaves.get(rel) {
                Some(leaf) => {
                    if moved_under.get(rel.as_path()) != Some(&leaf.digest) {
                        return false;
                    }
                }
                None => {
                    if !vanished_under.contains(rel.as_path()) {
                        return false;
                    }
                }
            }
        }

        true
    }

    /// Plan which leaves `out` must skip on commit, or return `None` to ask the
    /// caller to retry. The second element carries any overlapped prefix set
    /// whose `DirMemo` entries must be stripped from `out.fresh_dirs`, and the
    /// third names any event loss that must keep guard currency `Untrusted`
    /// for one follow-up same-scope warm sweep:
    /// - `ScopeChange` when a scope-changing sweep commits whole after meeting
    ///   any noted prefix (or prefix-map eviction), avoiding `Retry`/`WouldBlock`
    ///   livelock while preventing silent drops under scope widening;
    /// - `OverlappedLook` when a same-scope sweep's read interval overlapped a
    ///   concurrent prefix observation window `[started_at, finished_at)` AND
    ///   disagreed with the post-look memo under that prefix.
    ///
    /// Any digest disagreement on a post-sweep non-`WriteDoor` path, or any
    /// uncovered unseen/ABA `FeedAbsorb`, returns `None` (`SweepCommit::Retry`).
    fn plan_sweep_skip(
        &self,
        out: &RootSweepOutput,
    ) -> Option<(
        Option<Overlaid>,
        std::collections::BTreeSet<PathBuf>,
        SweepPrefixLoss,
    )> {
        let same_scope = self.scope_seen.as_ref() == Some(&out.scope);
        if self.mut_seq == out.mut_seq
            && self.prefix_seq == out.prefix_seq
            && (same_scope || self.out_of_scope_seq == out.out_of_scope_seq)
        {
            return Some((
                None,
                std::collections::BTreeSet::new(),
                SweepPrefixLoss::None,
            ));
        }
        if same_scope {
            let (overlaid, overlapped) = self.recent_overlays_since(
                out.mut_seq,
                out.prefix_seq,
                out.started_order,
                out.finished_order,
            )?;
            let mut unseen_absorb_count = overlaid.unseen_absorb_paths.len();
            if !overlaid.digest_check_paths.is_empty() || !overlaid.unseen_absorb_paths.is_empty() {
                for (rel, entry) in &out.moved {
                    if overlaid.digest_check_paths.contains(rel)
                        && self.leaf_digest(rel) != Some(entry.digest)
                    {
                        return None;
                    }
                    if overlaid.unseen_absorb_paths.contains(rel) {
                        unseen_absorb_count = unseen_absorb_count.saturating_sub(1);
                    }
                }
                for rel in &out.vanished {
                    if overlaid.digest_check_paths.contains(rel) && self.leaf_digest(rel).is_some()
                    {
                        return None;
                    }
                    if overlaid.unseen_absorb_paths.contains(rel) {
                        unseen_absorb_count = unseen_absorb_count.saturating_sub(1);
                    }
                }
            }
            if unseen_absorb_count > 0 {
                return None;
            }
            let loss = if self.overlapped_prefixes_agree(out, &overlaid, &overlapped) {
                SweepPrefixLoss::None
            } else {
                SweepPrefixLoss::OverlappedLook
            };
            let skip = if overlaid.paths.is_empty() && overlaid.prefixes.is_empty() {
                None
            } else {
                Some(overlaid)
            };
            return Some((skip, overlapped, loss));
        }
        if self.mut_seq != out.mut_seq {
            return None;
        }
        let loss = if self.out_of_scope_seq == out.out_of_scope_seq {
            match self.recent_prefixes_since(out.prefix_seq, out.started_order, out.finished_order)
            {
                None => SweepPrefixLoss::ScopeChange,
                Some(recent) if !recent.suppress.is_empty() || !recent.overlapped.is_empty() => {
                    SweepPrefixLoss::ScopeChange
                }
                Some(_) => SweepPrefixLoss::None,
            }
        } else {
            SweepPrefixLoss::ScopeChangeOutOfScope
        };
        Some((None, std::collections::BTreeSet::new(), loss))
    }

    /// Whether this memo holds a verified full-observation baseline with zero
    /// unabsorbed event losses. Unlike [`Self::guard_currency`], a clean full
    /// observation with `Calibration::Unavailable` still verifies disk truth
    /// and caches `self.served` / `self.served_mirror` (keeping `heap_bytes()`
    /// calibration delta monotonic for `floor_census`).
    fn observation_verified(&self) -> bool {
        self.scope_seen.is_some() && !self.restored_unobserved && self.pending_losses() == 0
    }

    /// The served fold of the current resident state (merkle-spec §6.8): the
    /// ONE tree's incrementally maintained fold, spelled under the serving
    /// law. O(dirty vertices) on a recompute; a quiet cache serves the
    /// memoized value. The flat build ([`served_root`]) is never paid here.
    ///
    /// While `!self.observation_verified()` (unobserved baseline, checkpoint
    /// restore before sweep, or unabsorbed event losses such as
    /// `OverlappedLook`), the folded root is still returned to callers
    /// (`overlay_root()`), while `self.served` and `*self.served_mirror` stay
    /// `None` so fast-path named reads never adopt an unverified root.
    fn served_fold(&mut self, version: u32) -> model::MerkleRoot {
        let verified = self.observation_verified();
        if verified
            && let Some((v, cached)) = &self.served
            && *v == version
        {
            let mut mirror = self
                .served_mirror
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if mirror.as_ref() != Some(cached) {
                *mirror = Some(cached.clone());
            }
            return cached.clone();
        }
        self.served_folds += 1;
        let folded = model::RootVersion::law2(version).token(self.tree.fingerprint());
        self.record_served_root(&folded);
        if verified {
            self.served = Some((version, folded.clone()));
            *self
                .served_mirror
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(folded.clone());
        } else {
            self.served = None;
            *self
                .served_mirror
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
        folded
    }

    /// The locked-window observation of the run plane, served from this memo:
    /// the domain's current [`DomainLeaves`] — plain-walk semantics, byte
    /// reads only for movers. Value-identical to [`domain_leaves_memoized`]
    /// over the same tree; what changes is where listings and digests come
    /// from (the resident dir + leaf memos instead of a fresh walk and the
    /// caller's drawer memo).
    ///
    /// # Errors
    /// I/O failure loading the domain config, traversing the root, `stat`ing
    /// a member, or reading a member whose identity moved.
    pub fn domain_leaves(&mut self, root: &WorkspaceRoot) -> io::Result<DomainLeaves> {
        let scope = self.observe_current(root, ObserveLaw::Plain)?;
        Ok(DomainLeaves {
            leaves: self.rows(),
            domain: scope.domain,
        })
    }

    /// One observation of the domain through the resident memos — the shared
    /// core of [`root`](Self::root), [`domain_leaves`](Self::domain_leaves),
    /// and the guarded bracket observations ([`guard::StepGuard::open_cached`]
    /// / [`guard::StepGuard::close_cached`]).
    ///
    /// The walk and the `stat`s are live: the member SET is observed now, and
    /// every member's identity is checked now. Listings are served from the
    /// dir memo for unmoved directories; digests from the leaf memo for
    /// unmoved members; moved members are re-read under the §6.2 stable-read
    /// law ([`stable::read_settled`]: `O_NOFOLLOW`, fd identity fstatted
    /// before and after the bytes, feed-generation fence), in parallel across
    /// members above [`PARALLEL_READ_FLOOR`] movers. On success the
    /// leaf memo holds exactly the observed generation — vanished members
    /// are dropped, so the memo cannot outlive its corpus.
    ///
    /// Reuse is gated by the watermark trust close (merkle-spec §6.2), never
    /// by `StatKey` equality alone: an entry whose stamps sit inside the
    /// calibrated racy window of its record watermark is re-read even when
    /// its key is byte-identical — the same-quantum in-place write is
    /// exactly what the key compare cannot see.
    pub(crate) fn observe(
        &mut self,
        root: &WorkspaceRoot,
        scope: &domain::Scope,
        law: ObserveLaw,
    ) -> Result<ObservedDomain, ObserveRefusal> {
        self.observe_with(root, scope, law, PARALLEL_READ_FLOOR)
    }

    /// [`observe`](Self::observe) with the mover-read fan-out floor named:
    /// below `read_floor` movers the reads run on the caller's thread. The
    /// equivalence gate drives both sides of the floor through this one body.
    fn observe_with(
        &mut self,
        root: &WorkspaceRoot,
        scope: &domain::Scope,
        law: ObserveLaw,
        read_floor: usize,
    ) -> Result<ObservedDomain, ObserveRefusal> {
        let offenders = self.observe_in_place(root, scope, law, read_floor, None)?;
        Ok((self.rows(), offenders))
    }

    /// The observation itself: bring the leaf memo and the resident tree to
    /// the generation on disk, and return the symlink offenders the walk
    /// recorded. The cost follows what moved: a pass that finds every
    /// member's record still trusted pays the walk, the stat sweep and one
    /// ordered compare, and changes nothing. A pass whose `scope` the disk has
    /// left by the end of its reads refuses, and the leaves and the tree stay
    /// as they were.
    #[allow(clippy::too_many_lines)]
    fn observe_in_place(
        &mut self,
        root: &WorkspaceRoot,
        scope: &domain::Scope,
        law: ObserveLaw,
        read_floor: usize,
        max_movers: Option<usize>,
    ) -> Result<Vec<String>, ObserveRefusal> {
        // Losses counted before the pass are re-derived by the pass (a
        // completed observation IS the full sweep the rescan ladder floors
        // at); losses landing mid-pass stay unabsorbed. Counted at entry so
        // an aborted sweep still shows on the §7(d) counter.
        self.sweeps += 1;
        self.next_sweep_start_seq += 1;
        let sweep_start_seq = self.next_sweep_start_seq;
        let started_order = ObservationOrder::now();
        let losses_at_start = self.feed.losses();
        let trust = self.trust_context(root);
        let (mut rels, mut offenders, fresh_dirs, listings) =
            Self::walk_tree(&self.dirs, &root.0, &scope.domain, law, trust)?;
        // The listings are facts about the tree either way — recorded even
        // when the guarded law refuses below, exactly as a fresh walk's
        // enumeration cost is paid before its verdict.
        self.dirs = fresh_dirs;
        self.listings += listings;
        // The walk completed; offenders ride back to the caller sorted (the
        // strict walk's discipline). The guard judges pre-existing vs
        // appeared — this cache only observes.
        offenders.sort();
        rels.sort();
        #[cfg(test)]
        pass_moment::reached(pass_moment::Moment::Walked);
        let identities = if law == ObserveLaw::Moving {
            present_identities(&root.0, &rels, PARALLEL_STAT_FLOOR)?
        } else {
            member_identities(&root.0, &rels, PARALLEL_STAT_FLOOR)?
        };
        #[cfg(test)]
        pass_moment::reached(pass_moment::Moment::Identified);
        self.member_stats += identities.len() as u64;
        // One ordered merge of the observed members against the leaf memo.
        // A member whose record the trust decision clears is left exactly as
        // it stands, so a pass that finds nothing moved touches no map and no
        // tree node. What the merge names is the difference alone: the movers
        // to read, and the remembered members the walk no longer lists.
        let mut movers: Vec<Mover> = Vec::new();
        let mut vanished: Vec<PathBuf> = Vec::new();
        {
            let mut remembered = self.leaves.iter().peekable();
            for (rel, key) in identities {
                while let Some((prior, _)) = remembered.peek() {
                    if **prior == rel || prior.as_path() > rel.as_path() {
                        break;
                    }
                    vanished.push((*prior).clone());
                    remembered.next();
                }
                match remembered.peek() {
                    Some((prior, seen)) if **prior == rel => {
                        if !(seen.key == key && trust.trusts(&key, seen.seen)) {
                            movers.push(Mover {
                                rel,
                                key_matched: seen.key == key,
                            });
                        }
                        remembered.next();
                    }
                    _ => movers.push(Mover {
                        rel,
                        key_matched: false,
                    }),
                }
            }
            vanished.extend(remembered.map(|(prior, _)| prior.clone()));
        }
        // Check the caller's mover bound BEFORE reading or hashing any mover's
        // bytes so a burst of changes under a lock exits immediately without
        // paying I/O for files the caller would discard.
        if let Some(limit) = max_movers
            && movers.len().saturating_add(vanished.len()) > limit
        {
            return Err(ObserveRefusal::TooManyMovers);
        }
        // Movers are read in parallel across members (on a cold memo every
        // member is one). A refusal leaves the leaf memo as it was.
        let moved = self.read_moved(root, &movers, law, trust, read_floor, &mut vanished)?;
        // The memo takes nothing of a pass whose rules the disk has left: the
        // members were chosen by the old ones and the config read by the new.
        if !scope_on_disk(root, scope) {
            return Err(ObserveRefusal::ScopeMoved);
        }
        // The resident tree follows the observed generation (merkle-spec
        // §6.1): removals first — a same-name kind swap across generations
        // must never compose a transient §4.4 collision — then the movers.
        // Every absorbed change stamps its chain in the same act (§6.3): one
        // clock read serves the pass — every stamped value is one past the
        // tip as of the pass, which stays strictly greater than any token
        // minted before the change was absorbed.
        let had_retained = self.scope_seen.is_none() && !self.leaves.is_empty();
        let bulk = had_retained || vanished.len().saturating_add(moved.len()) > LEAF_LOG_CAP;
        let record_log = !bulk;
        let mut advanced = false;
        let stamp_seq = self.stamps.as_ref().map(|s| (s.clock)() + 1);
        for rel in &vanished {
            self.journal_foreign_move(rel, None);
            let removed = self.tree.remove_leaf(rel);
            if removed && let Some(seq) = stamp_seq {
                self.tree.stamp_chain(rel, seq);
            }
            advanced |= removed;
            self.remove_leaf_entry(rel, record_log);
        }
        for (rel, entry) in moved {
            self.journal_foreign_move(&rel, Some(entry.digest));
            let set = self.tree.set_leaf(&rel, entry.digest);
            if set && let Some(seq) = stamp_seq {
                self.tree.stamp_chain(&rel, seq);
            }
            advanced |= set;
            self.insert_leaf_entry(rel, entry, record_log);
        }
        if had_retained {
            advanced |= self.index_retained_leaves(stamp_seq, None);
        }
        if bulk {
            self.reset_leaf_log();
        }
        if advanced {
            self.served = None;
        }
        if self.scope_seen.as_ref() != Some(scope) {
            self.served = None;
        }
        self.scope_seen = Some(scope.clone());
        self.acked_losses = self.acked_losses.max(losses_at_start);
        // This pass re-verified every member's identity against disk, so
        // restored rows are no longer taking anything on a previous process's
        // word (§6.5).
        self.restored_unobserved = false;
        self.committed_sweep_start_seq = self.committed_sweep_start_seq.max(sweep_start_seq);
        self.committed_sweep_order = self.committed_sweep_order.max(started_order);
        self.observe_seq += 1;
        self.observed_membership_seq = self.membership_seq;
        self.mut_seq += 1;
        Ok(offenders)
    }

    /// The memo's leaves as name-keyed rows (merkle-spec §4/§9 raw name
    /// bytes) — the shape every consumer of an observation folds or compares
    /// in.
    fn rows(&self) -> BTreeMap<Vec<u8>, [u8; 32]> {
        self.leaves
            .iter()
            .map(|(rel, entry)| (hash_name(rel).to_vec(), entry.digest))
            .collect()
    }

    /// Read and hash every mover ([`read_movers`]) and keep the pass's
    /// counters exactly as the serial loop kept them: every mover up to and
    /// including the first refusal in sorted order counts as attempted. The
    /// movers that were gone at their read ([`ObserveLaw::Moving`]) join
    /// `vanished`.
    fn read_moved(
        &mut self,
        root: &WorkspaceRoot,
        movers: &[Mover],
        law: ObserveLaw,
        trust: stable::TrustCtx,
        read_floor: usize,
        vanished: &mut Vec<PathBuf>,
    ) -> Result<Vec<(PathBuf, LeafSeen)>, ObserveRefusal> {
        let (reads, refusal) = read_movers(root, movers, law, &self.feed, read_floor);
        self.reads += (reads.len() + usize::from(refusal.is_some())) as u64;
        if refusal.is_none() {
            // The reads are in mover order: a mover without one was gone.
            let mut read = reads.iter().map(|(idx, _)| *idx).peekable();
            for (idx, mover) in movers.iter().enumerate() {
                if read.next_if_eq(&idx).is_none() {
                    vanished.push(mover.rel.clone());
                }
            }
        }
        let mut moved = Vec::with_capacity(reads.len());
        for (idx, read) in reads {
            let candidate = &movers[idx];
            if candidate.key_matched {
                // The watermark's own re-read — the trust close's instrument.
                self.watermark_rereads += 1;
            }
            if !read.settled {
                // A still-open in-place writer (§6.2 row 5): the leaf is
                // SUSPECT — served this pass, never trusted.
                self.suspect_reads += 1;
            }
            if !read.fence_clean {
                self.fenced_reads += 1;
            }
            let seen = if read.settled && read.fence_clean {
                trust.record_seen()
            } else {
                None
            };
            // The fd-true identity of the bytes actually hashed — never the
            // walk's path stat, which the minting write can race.
            moved.push((
                candidate.rel.clone(),
                LeafSeen {
                    key: read.key,
                    digest: read.digest,
                    seen,
                },
            ));
        }
        match refusal {
            Some(refusal) => {
                if self.scope_seen.is_none()
                    && self.active_sweeps.load(Ordering::Acquire) == 0
                    && matches!(&refusal, ObserveRefusal::Io(err) if is_caller_left(err))
                {
                    self.retain_partial_leaves(moved);
                }
                Err(refusal)
            }
            None => Ok(moved),
        }
    }

    /// The trust context this pass runs under: calibrate lazily at the first
    /// observation (the cache's workspace open — merkle-spec §6.2 row 2),
    /// then capture the pass watermark from the probe file's own clock. Any
    /// gap — probe unavailable, watermark capture failure — degrades to the
    /// untrusted floor (reuse nothing, spoil every record), LOUDLY, never to
    /// silent trust.
    fn trust_context(&mut self, root: &WorkspaceRoot) -> stable::TrustCtx {
        trust_context_with(root, &mut self.calibration)
    }

    /// [`hash_domain`]'s traversal, with the listing of an unmoved directory
    /// taken from memory instead of from a `read_dir`, parallel across
    /// subtrees.
    ///
    /// A directory's own `mtime`/`ctime` move when an entry is created,
    /// removed, or renamed inside it — that is what a directory's timestamps
    /// ARE — so an unmoved directory has the entry set it had last time. It
    /// says nothing about the CONTENT of the files in it, which is why every
    /// member is still `stat`ed by the caller: this memo skips enumeration, and
    /// never a member's own currency check.
    ///
    /// Same evidence-not-proof standing as [`StatKey`], and it fails the safe
    /// way: an unreadable directory stat re-enumerates rather than trusting
    /// what it remembers.
    ///
    /// The parallel walk itself is [`listing::scan_tree`]; the first scan
    /// error refuses the sweep.
    ///
    /// Returns `(member files, symlink offenders, fresh dir memo, enumerations
    /// run)`. Offenders are non-empty only under [`ObserveLaw::Guarded`]; the
    /// walk COMPLETES and hands them back for [`guard::StepGuard`] to judge
    /// (pre-existing recorded, in-window appearance refused), matching the
    /// strict walk's sorted-list discipline.
    fn walk_tree(
        prior: &DirMemo,
        root: &Path,
        domain: &domain::Domain,
        law: ObserveLaw,
        trust: stable::TrustCtx,
    ) -> io::Result<(Vec<PathBuf>, Vec<String>, DirMemo, u64)> {
        let prior = listing::Prior::of(prior, trust);
        let posture = if law == ObserveLaw::Moving {
            listing::Posture::Moving
        } else {
            listing::Posture::Strict
        };
        let scan = listing::scan_tree(&prior, root, posture, |rel, entries| {
            let (files, subdirs, offenders) = classify(entries, rel, domain, law);
            ((files, offenders), subdirs)
        })?;
        if let Some(err) = scan.err {
            return Err(err);
        }
        let mut files = Vec::new();
        let mut offenders = Vec::new();
        for (_, (mut dir_files, mut dir_offenders)) in scan.found {
            files.append(&mut dir_files);
            offenders.append(&mut dir_offenders);
        }
        let dirs = scan.dirs.into_iter().collect();
        Ok((files, offenders, dirs, scan.enumerated))
    }

    /// How many directories this memo has ENUMERATED (`read_dir`) over its
    /// life, as against re-used from the listing memo. The walk's counterpart
    /// to [`leaves_read`](Self::leaves_read).
    #[must_use]
    pub fn listings(&self) -> u64 {
        self.listings
    }

    /// The memo's recorded §12.2 leaf digest for one member, if present.
    #[must_use]
    pub fn leaf_digest(&self, rel: &Path) -> Option<[u8; 32]> {
        self.leaves.get(rel).map(|entry| entry.digest)
    }

    /// The memo's current leaf set — member → §12.2 leaf digest, as of the
    /// last [`root`](Self::root) pass. The incremental rebuild arm's delta
    /// input ([`update_corpus`]): each digest was byte-derived when its
    /// [`StatKey`] last moved, the same evidence grade the reuse check runs
    /// on. A clone, so callers take it only on the rebuild path — never per
    /// currency pass (the hot path stays allocation-free).
    #[must_use]
    pub fn leaf_digests(&self) -> model::Leaves {
        self.leaves
            .iter()
            .map(|(rel, entry)| (rel.clone(), entry.digest))
            .collect()
    }

    /// An `O(1)` persistent snapshot of this memo's current leaf set, safe to
    /// materialize or diff completely outside `Mutex<DomainCache>`.
    #[must_use]
    pub fn leaves_snapshot(&self) -> LeafSnapshot {
        LeafSnapshot {
            leaves: self.leaves.clone(),
        }
    }

    /// The movers between `prior` — a build's recorded leaf set — and this
    /// memo's leaf set ([`leaf_delta`]): the incremental pass's input
    /// (merkle-spec §6.8). One ordered merge, no copy of either set; take it
    /// with [`Self::overlay_root`] under one lock hold so the movers and the
    /// minted root describe the same set.
    #[must_use]
    pub fn leaf_delta(&self, prior: &model::Leaves) -> Vec<LeafMove> {
        leaf_delta(
            prior,
            self.leaves.iter().map(|(rel, entry)| (rel, entry.digest)),
        )
    }

    /// Derive the movers since a prior build stamped with `since_root` in
    /// `O(moved log corpus)` when `since_root` stands inside the retained
    /// leaf-change log, or return an `O(1)` [`LeafSnapshot`] fallback so the
    /// caller drops `Mutex<DomainCache>` before running the full merge
    /// unlocked (merkle-spec §6.8).
    #[must_use]
    pub fn leaf_delta_plan(
        &self,
        since_root: Option<&model::MerkleRoot>,
        prior: &model::Leaves,
    ) -> LeafDeltaPlan {
        if let Some(root) = since_root
            && let Some(point) = self.root_to_leaf_seq.get(&root.0)
            && point.seq >= self.leaf_log_floor
        {
            let mut candidates: std::collections::BTreeSet<&PathBuf> = point.ahead.iter().collect();
            for (seq, rel) in self.leaf_log.iter().rev() {
                if *seq <= point.seq {
                    break;
                }
                candidates.insert(rel);
            }
            let mut moves = Vec::with_capacity(candidates.len());
            for rel in candidates {
                let was = prior.get(rel).copied();
                let now = self.leaves.get(rel).map(|s| s.digest);
                if was != now {
                    moves.push((rel.clone(), now));
                }
            }
            #[cfg(debug_assertions)]
            if self.leaves.len() <= 5_000 {
                debug_assert_eq!(
                    moves,
                    self.leaf_delta(prior),
                    "O(moved) leaf_delta_plan diverged from full leaf_delta"
                );
            }
            return LeafDeltaPlan::Ready(moves);
        }
        LeafDeltaPlan::Fallback(self.leaves_snapshot())
    }

    /// Derive every member path whose leaf moved in this memo after
    /// `since_root` (each paired with its current digest, or `None` if
    /// removed) in `O(moved log corpus)`, or return an `O(1)`
    /// [`LeafSnapshot`] fallback when `since_root` is outside the retained
    /// leaf-change log (merkle-spec §6.8).
    ///
    /// A path that moved and reverted back to its digest at `since_root` may
    /// still appear in [`RootMovesPlan::Ready`] with its current digest; the
    /// caller filters no-op moves against its own baseline.
    #[must_use]
    pub fn root_moves_plan(&self, since_root: &model::MerkleRoot) -> RootMovesPlan {
        if let Some(point) = self.root_to_leaf_seq.get(&since_root.0)
            && point.seq >= self.leaf_log_floor
        {
            let mut candidates: std::collections::BTreeSet<&PathBuf> = point.ahead.iter().collect();
            for (seq, rel) in self.leaf_log.iter().rev() {
                if *seq <= point.seq {
                    break;
                }
                candidates.insert(rel);
            }
            let moves = candidates
                .into_iter()
                .map(|rel| (rel.clone(), self.leaves.get(rel).map(|s| s.digest)))
                .collect();
            return RootMovesPlan::Ready(moves);
        }
        RootMovesPlan::Fallback(self.leaves_snapshot())
    }

    /// The directory listings this memo keeps, for a walk of a plane beside it
    /// (`base-projection.md` §7). They are evidence, checked per directory by
    /// the walk that uses them, so they may be taken at any time and are never
    /// stale to it. `O(1)`, zero disk I/O: [`KeptListings::open`] captures the
    /// watermark once the memo is released.
    #[must_use]
    pub fn kept_listings(&self) -> KeptListings {
        KeptListings {
            dirs: self.dirs.clone(),
            calibration: self.calibration.clone(),
        }
    }

    /// [`walk_extension`]'s answer for the tree as the last observation saw
    /// it, sorted, out of the listings that observation kept: no walk, no
    /// stat. Empty before any observation.
    pub(crate) fn listed_extension(&self, ext: &str) -> Vec<PathBuf> {
        let Some(scope) = &self.scope_seen else {
            return Vec::new();
        };
        let mut rels: Vec<PathBuf> = self
            .dirs
            .iter()
            .flat_map(|(dir, seen)| {
                seen.entries
                    .iter()
                    .filter(|entry| entry.name.to_str().is_some())
                    .map(move |entry| (dir.join(&entry.name), entry))
            })
            .filter(|(rel, entry)| extension_member(entry, rel, &scope.domain, ext))
            .map(|(rel, _)| rel)
            .collect();
        rels.sort();
        rels
    }

    /// What the push plane's backstop (merkle-spec §6.7, detect row) compares
    /// disk against: the domain as last observed plus an `O(1)` persistent
    /// snapshot of every recorded leaf and the calibration. Taken under the
    /// memo lock in `O(1)` with zero disk I/O; [`backstop_movers`] captures
    /// the watermark and evaluates trust unlocked. `None` before any
    /// observation has landed.
    pub fn backstop_snapshot(&mut self, _root: &WorkspaceRoot) -> Option<BackstopSnapshot> {
        let scope = self.scope_seen.clone()?;
        Some(BackstopSnapshot {
            scope,
            leaves: self.leaves.clone(),
            calibration: self.calibration.clone(),
        })
    }

    /// Whether this memo's record of `rel` is the file `on_disk` names
    /// (merkle-spec §6.7, the named document): absent on both sides, or the
    /// same [`StatKey`] on a record the §6.2 close trusts without a byte
    /// read. `false` is a reason to re-read that one member, never a verdict
    /// on its content. O(1): no walk, no stat, no watermark write.
    #[must_use]
    pub fn records_member(&self, rel: &Path, on_disk: Option<&StatKey>) -> bool {
        match (self.leaves.get(rel), on_disk) {
            (None, None) => true,
            (Some(seen), Some(key)) => {
                seen.key == *key
                    && match (&self.calibration, seen.seen) {
                        (Some(stable::Calibration::Measured { granule_ns }), Some(at)) => {
                            !stable::racy(key, at, *granule_ns)
                        }
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    /// Own-write overlay, insert/update half (merkle-spec §6.1): the commit
    /// KNOWS the bytes it wrote — replace that leaf and re-fold the ancestor
    /// chain in the resident tree, synchronously. `root_after` then comes
    /// from [`Self::chain_root`], never a second corpus read: the overlay
    /// is MORE correct than a re-read, because a foreign write racing the
    /// commit never silently enters the folded baseline
    /// ([`DomainLeaves::overlay`]'s own doc law — that overlay stays the
    /// correctness law; this is the same law through the resident structure).
    ///
    /// Membership follows the current domain generation (last observation
    /// or last [`overlay_membership`](Self::overlay_membership)): a path
    /// outside it is ignored (`Ok(false)`), exactly
    /// [`DomainLeaves::overlay`]'s filter.
    /// The path's memo entry is deliberately spoiled (§6.2's own word): the
    /// next observation re-reads that member once instead of trusting a stat
    /// raced by the write that minted it.
    ///
    /// Returns whether the tree advanced.
    ///
    /// # Errors
    /// No observation has landed yet — an overlay without a baseline is a
    /// caller-order defect, refused rather than guessed around.
    pub fn overlay_leaf(&mut self, rel: &Path, digest: [u8; 32]) -> io::Result<bool> {
        self.journal_own_leaf(rel, Some(digest));
        self.set_overlay_leaf(
            rel,
            digest,
            PathOverlayKind::WriteDoor,
            ObservationOrder::ZERO,
        )
    }

    /// [`Self::overlay_leaf`] for a change no door wrote, read from disk by
    /// the event feed (merkle-spec §6.4): the same leaf move, which the
    /// journal keeps off the chain ([`Self::chain_root`]).
    ///
    /// # Errors
    /// As [`Self::overlay_leaf`].
    pub fn absorb_leaf(&mut self, rel: &Path, digest: [u8; 32]) -> io::Result<bool> {
        self.absorb_leaf_at(rel, digest, ObservationOrder::ZERO)
    }

    /// Like [`Self::absorb_leaf`], tagging the absorb with the pre-read
    /// [`ObservationOrder`] captured strictly before reading disk.
    ///
    /// # Errors
    /// As [`Self::overlay_leaf`].
    pub fn absorb_leaf_at(
        &mut self,
        rel: &Path,
        digest: [u8; 32],
        started_at: ObservationOrder,
    ) -> io::Result<bool> {
        if self.overlay_scope()?.domain.contains(rel) {
            self.journal_foreign_move(rel, Some(digest));
        }
        self.set_overlay_leaf(rel, digest, PathOverlayKind::FeedAbsorb, started_at)
    }

    fn set_overlay_leaf(
        &mut self,
        rel: &Path,
        digest: [u8; 32],
        kind: PathOverlayKind,
        started_at: ObservationOrder,
    ) -> io::Result<bool> {
        let domain = &self.overlay_scope()?.domain;
        if !domain.contains(rel) {
            if self.active_sweeps.load(Ordering::Acquire) > 0 {
                self.out_of_scope_seq += 1;
            }
            return Ok(false);
        }
        if !self.tree.set_leaf(rel, digest) {
            if self.scope_seen.is_some() && self.active_sweeps.load(Ordering::Acquire) > 0 {
                let echo_kind = match kind {
                    PathOverlayKind::WriteDoor => PathOverlayKind::WriteDoor,
                    PathOverlayKind::FeedAbsorb | PathOverlayKind::FeedEcho => {
                        PathOverlayKind::FeedEcho
                    }
                };
                self.record_overlay_path(rel, echo_kind, started_at);
            }
            return Ok(false);
        }
        self.stamp_advance(rel);
        self.insert_leaf_entry(
            rel.to_path_buf(),
            LeafSeen {
                key: StatKey::spoiled(),
                digest,
                seen: None,
            },
            true,
        );
        self.served = None;
        self.record_overlay_path(rel, kind, started_at);
        Ok(true)
    }

    /// Own-write overlay, removal half: a governed `remove` unlinked the
    /// leaf — the next fold composes the tree without it (merkle-spec §8,
    /// death Delta; no tombstone). Same domain filter, same spoiling
    /// posture (the memo entry simply leaves), same advance report as
    /// [`Self::overlay_leaf`].
    ///
    /// # Errors
    /// No observation has landed yet (as [`Self::overlay_leaf`]).
    pub fn overlay_remove(&mut self, rel: &Path) -> io::Result<bool> {
        self.journal_own_leaf(rel, None);
        self.remove_overlay_leaf(rel, PathOverlayKind::WriteDoor, ObservationOrder::ZERO)
    }

    /// [`Self::overlay_remove`] for an unlink no door made (as
    /// [`Self::absorb_leaf`]).
    ///
    /// # Errors
    /// As [`Self::overlay_leaf`].
    pub fn absorb_remove(&mut self, rel: &Path) -> io::Result<bool> {
        self.absorb_remove_at(rel, ObservationOrder::ZERO)
    }

    /// Like [`Self::absorb_remove`], tagging the removal with the pre-read
    /// [`ObservationOrder`] captured strictly before reading disk.
    ///
    /// # Errors
    /// As [`Self::overlay_leaf`].
    pub fn absorb_remove_at(
        &mut self,
        rel: &Path,
        started_at: ObservationOrder,
    ) -> io::Result<bool> {
        self.journal_foreign_move(rel, None);
        self.remove_overlay_leaf(rel, PathOverlayKind::FeedAbsorb, started_at)
    }

    fn remove_overlay_leaf(
        &mut self,
        rel: &Path,
        kind: PathOverlayKind,
        started_at: ObservationOrder,
    ) -> io::Result<bool> {
        let domain = &self.overlay_scope()?.domain;
        if !domain.contains(rel) {
            if self.active_sweeps.load(Ordering::Acquire) > 0 {
                self.out_of_scope_seq += 1;
            }
            return Ok(false);
        }
        if !self.tree.remove_leaf(rel) {
            if self.scope_seen.is_some() && self.active_sweeps.load(Ordering::Acquire) > 0 {
                let echo_kind = match kind {
                    PathOverlayKind::WriteDoor => PathOverlayKind::WriteDoor,
                    PathOverlayKind::FeedAbsorb | PathOverlayKind::FeedEcho => {
                        PathOverlayKind::FeedEcho
                    }
                };
                self.record_overlay_path(rel, echo_kind, started_at);
            }
            return Ok(false);
        }
        self.stamp_advance(rel);
        self.remove_leaf_entry(rel, true);
        self.served = None;
        self.record_overlay_path(rel, kind, started_at);
        Ok(true)
    }

    /// Member paths currently in the resident memo under directory `prefix`
    /// (`rel.starts_with(prefix)`). Used when a directory is removed or renamed
    /// away so its departed members leave the overlay without a full-tree sweep.
    #[must_use]
    pub fn members_under(&self, prefix: &Path) -> Vec<PathBuf> {
        self.leaves
            .range_from(prefix)
            .take_while(|(rel, _)| rel.starts_with(prefix))
            .map(|(rel, _)| rel.clone())
            .collect()
    }

    /// Bounded variant of [`Self::members_under`]: returns `None` as soon as
    /// more than `limit` cached members match `prefix`, avoiding unbounded
    /// allocation when a large directory is removed or renamed away.
    #[must_use]
    pub fn members_under_capped(&self, prefix: &Path, limit: usize) -> Option<Vec<PathBuf>> {
        let mut out = Vec::new();
        for (rel, _) in self
            .leaves
            .range_from(prefix)
            .take_while(|(rel, _)| rel.starts_with(prefix))
        {
            if out.len() >= limit {
                return None;
            }
            out.push(rel.clone());
        }
        Some(out)
    }

    /// Own-write overlay, membership half (merkle-spec §6.1): a domain-config
    /// write knows the Domain it just wrote — impose that generation on the
    /// overlay's current leaves. Departed members drop; version and ignore
    /// rules update; no disk walk; a path the new Domain admits but the
    /// overlay does not already hold is not read. New rules can admit such a
    /// path, so they note a loss: nothing is vouched until a full observation
    /// has read it. A foreign rewrite of a remaining member stays out.
    ///
    /// Returns whether the tree advanced (leaf set or domain generation
    /// moved).
    ///
    /// # Errors
    /// No observation has landed yet (as [`Self::overlay_leaf`]).
    pub fn overlay_membership(&mut self, scope: domain::Scope) -> io::Result<bool> {
        let same_rules = self.overlay_scope()?.domain.same_rules(&scope.domain);
        let domain = &scope.domain;
        // Skip the O(corpus) membership scan when custom ignore rules did not
        // change or when the new domain has no custom ignore rules at all
        // (membership can only widen; existing members already passed the
        // structural *.md + dot-segment floor).
        let departed: Vec<PathBuf> = if same_rules || !domain.has_rules() {
            Vec::new()
        } else {
            self.leaves
                .keys()
                .filter(|rel| !domain.contains(rel))
                .cloned()
                .collect()
        };
        let bulk = departed.len() > LEAF_LOG_CAP;
        let record_log = !bulk;
        for rel in &departed {
            // Its leaf at the mark, for the pass below.
            self.journal_foreign_move(rel, None);
            let _ = self.tree.remove_leaf(rel);
            self.remove_leaf_entry(rel, record_log);
            self.stamp_advance(rel);
        }
        if bulk {
            self.reset_leaf_log();
        }
        if let Some(journal) = &mut self.overlay_journal {
            for (rel, leaf) in &mut journal.moved {
                // Dropped from the memo above, or gone from it before by a
                // foreign unlink: it leaves the chain by this write, if it was
                // on it.
                if !domain.contains(rel) {
                    let on_chain = leaf.chain.is_some() && journal.scope.domain.contains(rel);
                    *leaf = JournalLeaf {
                        chain: None,
                        own: true,
                        left: leaf.left || on_chain,
                    };
                }
            }
            journal.scope = scope.clone();
        }
        let changed = self.scope_seen.as_ref() != Some(&scope) || !departed.is_empty();
        let new_rules = self
            .scope_seen
            .as_ref()
            .is_none_or(|seen| seen.domain != scope.domain);
        self.scope_seen = Some(scope);
        if new_rules {
            self.feed.note_loss("domain rules moved by a commit");
        }
        if changed {
            self.served = None;
            self.membership_seq += 1;
            self.mut_seq += 1;
        } else {
            self.note_concurrent_membership();
        }
        Ok(changed)
    }

    /// Own-write overlay of a domain config, both halves in one act
    /// (merkle-spec §6.1): the membership `scope` defines, then the config's
    /// own leaf, `None` when the commit unlinked it. The leaf comes second
    /// because the new rules say whether the config is a member.
    ///
    /// Returns whether the tree advanced.
    ///
    /// # Errors
    /// No observation has landed yet (as [`Self::overlay_leaf`]).
    pub fn overlay_config(
        &mut self,
        rel: &Path,
        digest: Option<[u8; 32]>,
        scope: domain::Scope,
    ) -> io::Result<bool> {
        let membership = self.overlay_membership(scope)?;
        let leaf = match digest {
            Some(digest) => self.overlay_leaf(rel, digest)?,
            None => self.overlay_remove(rel)?,
        };
        Ok(membership || leaf)
    }

    /// Start the own-write overlay's journal at the current served root
    /// (merkle-spec §6.1), dropping what an earlier mark collected. Before
    /// any observation has landed there is no root to start from and no
    /// journal stands.
    pub fn mark_overlay_moves(&mut self) {
        self.overlay_journal =
            self.overlay_root()
                .ok()
                .zip(self.scope_seen.clone())
                .map(|(since, scope)| OverlayJournal {
                    since,
                    scope_since: scope.clone(),
                    scope,
                    moved: BTreeMap::new(),
                });
    }

    /// Restart the journal at the chain root ([`Self::chain_root`]), after
    /// the frame that carries the overlay's moves is recorded: the leaves
    /// other observers moved stay off the chain. With no journal this is
    /// [`Self::mark_overlay_moves`].
    pub fn advance_overlay_mark(&mut self) {
        let Ok(since) = self.chain_root() else {
            return;
        };
        let Some(journal) = &mut self.overlay_journal else {
            self.mark_overlay_moves();
            return;
        };
        let moved = std::mem::take(&mut journal.moved);
        for (rel, leaf) in moved {
            let chain = journal.chain_leaf(&rel, &leaf);
            if self.leaves.get(&rel).map(|seen| seen.digest) != chain {
                let leaf = JournalLeaf {
                    chain,
                    own: false,
                    left: false,
                };
                journal.moved.insert(rel, leaf);
            }
        }
        journal.since = since;
        journal.scope_since = journal.scope.clone();
    }

    /// The scope the own-write overlay moved since the last mark, with the
    /// members its rules dropped. `None` when the chain's scope is the mark's,
    /// or no journal stands.
    #[must_use]
    pub fn overlay_rescope(&self) -> Option<OverlayRescope> {
        let journal = self.overlay_journal.as_ref()?;
        (journal.scope != journal.scope_since).then(|| OverlayRescope {
            before: journal.scope_since.clone(),
            now: journal.scope.clone(),
            left: journal
                .moved
                .iter()
                .filter(|(_, leaf)| leaf.left)
                .map(|(rel, _)| rel.clone())
                .collect(),
        })
    }

    /// What the own-write overlay wrote since the last mark, each path with
    /// the leaf it wrote: the leaf set at [`OverlayMoves::since`] with those
    /// paths replaced folds to [`OverlayMoves::root`]. A named path may hold
    /// the leaf it held at the mark. `None` when no journal stands; the leaf
    /// sets themselves ([`Self::leaf_digests`]) then say what moved.
    /// O(paths moved).
    #[must_use]
    pub fn overlay_moves(&mut self) -> Option<OverlayMoves> {
        let root = self.chain_root().ok()?;
        let journal = self.overlay_journal.as_ref()?;
        Some(OverlayMoves {
            since: journal.since.clone(),
            root,
            moved: journal
                .moved
                .iter()
                .filter(|(_, leaf)| leaf.own)
                .map(|(rel, leaf)| (rel.clone(), journal.chain_leaf(rel, leaf)))
                .collect(),
            scope: journal.scope.clone(),
        })
    }

    /// The root a commit through this memo leaves on the chain (merkle-spec
    /// §6.1): the leaf set at the last mark with the own-write overlay's
    /// leaves replaced. Leaves the feed or an observation moved since are
    /// folded as they stood at the mark; the memo itself keeps them. With no
    /// journal, or with no such leaf, this is [`Self::overlay_root`].
    ///
    /// # Errors
    /// No observation has landed yet (as [`Self::overlay_leaf`]).
    pub fn chain_root(&mut self) -> io::Result<model::MerkleRoot> {
        let served = self.overlay_root()?;
        let Some(journal) = &self.overlay_journal else {
            return Ok(served);
        };
        let version = journal.scope.domain.version();
        // Path, leaf on the chain, leaf in the memo.
        let ahead: Vec<_> = journal
            .moved
            .iter()
            .filter_map(|(rel, leaf)| {
                let chain = journal.chain_leaf(rel, leaf);
                let memo = self.leaves.get(rel).map(|seen| seen.digest);
                (chain != memo).then(|| (rel.clone(), chain, memo))
            })
            .collect();
        if ahead.is_empty() {
            let folded = model::RootVersion::law2(version).token(self.tree.fingerprint());
            self.record_root_point(&folded, Vec::new());
            return Ok(folded);
        }
        self.replace_tree_leaves(ahead.iter().map(|(rel, chain, _)| (rel, *chain)));
        let folded = model::RootVersion::law2(version).token(self.tree.fingerprint());
        self.replace_tree_leaves(ahead.iter().map(|(rel, _, memo)| (rel, *memo)));
        // A directory only the memo's leaves hold was pruned and composed
        // again without its §6.3 stamp.
        for (rel, _, _) in &ahead {
            self.stamp_advance(rel);
        }
        let ahead_paths = ahead.into_iter().map(|(rel, _, _)| rel).collect();
        self.record_root_point(&folded, ahead_paths);
        Ok(folded)
    }

    /// Set the resident tree's leaves at `leaves`, removals first so a name
    /// that changes kind never composes a transient §4.4 collision. The leaf
    /// memo is not touched.
    fn replace_tree_leaves<'a>(
        &mut self,
        leaves: impl Iterator<Item = (&'a PathBuf, Option<[u8; 32]>)> + Clone,
    ) {
        for (rel, _) in leaves.clone().filter(|(_, leaf)| leaf.is_none()) {
            self.tree.remove_leaf(rel);
        }
        for (rel, leaf) in leaves {
            if let Some(digest) = leaf {
                self.tree.set_leaf(rel, digest);
            }
        }
    }

    /// Journal a leaf the own-write overlay gives `rel`, before it lands.
    /// Recorded even when the memo already holds it: the feed can deliver a
    /// commit's bytes before the commit overlays them.
    fn journal_own_leaf(&mut self, rel: &Path, own: Option<[u8; 32]>) {
        let memo = self.leaves.get(rel).map(|seen| seen.digest);
        // Either domain: a path only the memo's admits (an outside config
        // edit widened it since the mark) enters the tree, and must be folded
        // back out of the chain.
        let in_memo = self
            .scope_seen
            .as_ref()
            .is_some_and(|scope| scope.domain.contains(rel));
        let Some(journal) = &mut self.overlay_journal else {
            return;
        };
        if journal.moved.contains_key(rel)
            || memo != own && (in_memo || journal.scope.domain.contains(rel))
        {
            journal.moved.insert(
                rel.to_path_buf(),
                JournalLeaf {
                    chain: own,
                    own: true,
                    left: false,
                },
            );
        }
    }

    /// Journal `rel` before the feed or an observation moves its leaf to
    /// `to`. A leaf back at the mark's value is no move: between doors the
    /// journal holds what differs from the mark, not every path ever seen.
    fn journal_foreign_move(&mut self, rel: &Path, to: Option<[u8; 32]>) {
        let Some(journal) = &mut self.overlay_journal else {
            return;
        };
        if let Some(leaf) = journal.moved.get(rel) {
            if !leaf.own && leaf.chain == to {
                journal.moved.remove(rel);
            }
            return;
        }
        let chain = self.leaves.get(rel).map(|seen| seen.digest);
        if chain != to {
            let leaf = JournalLeaf {
                chain,
                own: false,
                left: false,
            };
            journal.moved.insert(rel.to_path_buf(), leaf);
        }
    }

    /// Cross-thread [`ObservationOrder`] of the latest full observation
    /// committed on this memo.
    #[must_use]
    pub const fn committed_sweep_order(&self) -> ObservationOrder {
        self.committed_sweep_order
    }

    /// Adopt instance-spanning state from `old` right before replacing
    /// `*old = self` on `Rung::Rebaseline`:
    /// - overlay journal ([`Self::adopt_overlay_journal`]),
    /// - shared `served_mirror` handle (immediately publishing `self`'s folded
    ///   root so `Registry::served_mirrors` / `mirrored_head` stays live),
    /// - `committed_sweep_order` bounded by `rebaseline_started` (and cleared
    ///   when concurrent write-door overlays were preserved onto `self` for
    ///   re-verification) so an older or overlay-patched rebaseline never
    ///   causes a newer in-flight floor sweep to yield.
    pub fn adopt_from_rebaseline(
        &mut self,
        old: &mut DomainCache,
        rebaseline_started: ObservationOrder,
        preserved_concurrent: bool,
    ) {
        self.adopt_overlay_journal(old);
        self.served_mirror = Arc::clone(&old.served_mirror);
        self.active_floor_sweeps = Arc::clone(&old.active_floor_sweeps);
        self.defer_feed_absorb = Arc::clone(&old.defer_feed_absorb);
        if preserved_concurrent {
            self.served = None;
            *self
                .served_mirror
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
            self.committed_sweep_order = ObservationOrder::default();
        } else {
            if let Some((_, root)) = &self.served {
                *self
                    .served_mirror
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(root.clone());
            } else if self.scope_seen.is_some() {
                let _ = self.overlay_root();
            } else {
                *self
                    .served_mirror
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = None;
            }
            self.committed_sweep_order = self.committed_sweep_order.min(rebaseline_started);
        }
    }

    /// Take over `old`'s journal when this memo replaces it (merkle-spec
    /// §6.4, the re-baseline swap): what differs between the two is what the
    /// swap absorbed.
    pub fn adopt_overlay_journal(&mut self, old: &mut DomainCache) {
        let Some(mut journal) = old.overlay_journal.take() else {
            return;
        };
        let mut prior = old.leaves.iter().peekable();
        for (rel, entry) in self.leaves.iter() {
            let mut order = std::cmp::Ordering::Less;
            while let Some((was, prior_seen)) = prior.peek() {
                order = if was.as_os_str() == rel.as_os_str() {
                    std::cmp::Ordering::Equal
                } else {
                    (*was).cmp(rel)
                };
                match order {
                    std::cmp::Ordering::Less => {
                        journal.moved.entry((*was).clone()).or_insert(JournalLeaf {
                            chain: Some(prior_seen.digest),
                            own: false,
                            left: false,
                        });
                        prior.next();
                    }
                    std::cmp::Ordering::Equal => {
                        if prior_seen.digest != entry.digest {
                            journal.moved.entry(rel.clone()).or_insert(JournalLeaf {
                                chain: Some(prior_seen.digest),
                                own: false,
                                left: false,
                            });
                        }
                        prior.next();
                        break;
                    }
                    std::cmp::Ordering::Greater => break,
                }
            }
            if order != std::cmp::Ordering::Equal {
                journal.moved.entry(rel.clone()).or_insert(JournalLeaf {
                    chain: None,
                    own: false,
                    left: false,
                });
            }
        }
        for (was, prior_seen) in prior {
            journal.moved.entry(was.clone()).or_insert(JournalLeaf {
                chain: Some(prior_seen.digest),
                own: false,
                left: false,
            });
        }
        self.overlay_journal = Some(journal);
    }

    /// The memo's root, not a commit's `root_after` ([`Self::chain_root`]):
    /// the served root over the current overlay state — the resident tree's
    /// incremental fold (merkle-spec §6.8), spelled under hash-law 2: no
    /// walk, no stat, no byte read, O(dirty vertices).
    ///
    /// # Errors
    /// No observation has landed yet (as [`Self::overlay_leaf`]).
    pub fn overlay_root(&mut self) -> io::Result<model::MerkleRoot> {
        let version = self.overlay_scope()?.domain.version();
        Ok(self.served_fold(version))
    }

    /// Compute the served root with `delta` overlaid on this memo's resident
    /// tree iff the memo's current root matches `expected_root`, leaving the
    /// memo unchanged. Returns `None` when the memo has no baseline or has
    /// moved past `expected_root`.
    pub fn overlay_root_with_delta(
        &mut self,
        expected_root: &model::MerkleRoot,
        delta: &BTreeMap<PathBuf, Option<[u8; 32]>>,
    ) -> Option<model::MerkleRoot> {
        let version = self.overlay_scope().ok()?.domain.version();
        if self.served_fold(version) != *expected_root {
            return None;
        }
        let raw = self.tree.fingerprint_with_delta(delta);
        Some(model::RootVersion::law2(version).token(raw))
    }

    /// The cached served root, if the last fold is still current — a pure
    /// peek: no walk, no stat, no fold. `None` whenever any overlay or
    /// observation advanced the tree since the last fold (the advance clears
    /// the cache), so an equal answer proves the fold and the compared stamp
    /// describe one tree state. Evidence for LATENCY-ONLY skips (merkle-spec
    /// §6.7: the G11 quiet check, the §4.7 detect pre-check) — never what a
    /// served answer is stamped with.
    #[must_use]
    pub fn served_cached(&self) -> Option<&model::MerkleRoot> {
        self.served.as_ref().map(|(_, root)| root)
    }

    /// Clone the shared mirror of the latest folded served root, readable
    /// without acquiring the memo's mutex.
    #[must_use]
    pub fn served_mirror(&self) -> Arc<std::sync::RwLock<Option<model::MerkleRoot>>> {
        Arc::clone(&self.served_mirror)
    }

    /// Resolve one scope against the resident tree (merkle-spec §7 scope
    /// rows): root, folder, file leaf, `absent` — or the tree's two
    /// `scope_unresolved` refusals (§4.4 collision, kind conflict).
    ///
    /// # Errors
    /// [`resident::ScopeRefusal`] naming the refusing path.
    pub fn fold_at(&mut self, scope: &Path) -> Result<resident::ScopeFold, resident::ScopeRefusal> {
        self.tree.fold_at(scope)
    }

    /// May a pre-hold [`GuardedLeafRead`] be reused when the live path still
    /// has `live_meta`? Enforces the §6.2 watermark trust close: requires raw
    /// `StatKey` equality, a settled pre-hold read with a captured watermark,
    /// a calibrated granule (`Calibration::Measured`), and
    /// `!stable::racy(&read.key, seen, granule_ns)`. Under
    /// `calibration: None` (e.g. after `checkpoint::restore`),
    /// `Calibration::Unavailable`, an unsettled read, or a racy stamp, returns
    /// `false` so the caller re-reads live bytes. O(1): no I/O, no probe, no
    /// sleeping under `Mutex<DomainCache>` (matching [`Self::records_member`]).
    #[must_use]
    pub fn trusts_guarded_read(&self, read: &GuardedLeafRead, live_meta: &fs::Metadata) -> bool {
        if read.key != StatKey::of(live_meta) {
            return false;
        }
        match (&self.calibration, read.seen) {
            (Some(stable::Calibration::Measured { granule_ns }), Some(seen)) => {
                !stable::racy(&read.key, seen, *granule_ns)
            }
            _ => false,
        }
    }

    /// The SPELLED §5.4 premise token at `scope` — [`Self::fold_at`]'s raw
    /// value minted under the same (law-2, domain) identity the served root
    /// spells ([`served_root`]), so a scoped premise token and the served
    /// world token can never drift families. [`ScopeToken::Absent`] is
    /// lawful absence (§5.6), never an error.
    ///
    /// # Errors
    /// [`ScopeTokenError::Unresolved`] — §7's two `scope_unresolved` facts;
    /// [`ScopeTokenError::NoBaseline`] — no observation has landed yet, the
    /// same caller-order defect [`Self::overlay_leaf`] refuses.
    pub fn scope_token(&mut self, scope: &Path) -> Result<ScopeToken, ScopeTokenError> {
        let version = self
            .overlay_scope()
            .map_err(|_| ScopeTokenError::NoBaseline)?
            .domain
            .version();
        match self
            .tree
            .fold_at(scope)
            .map_err(ScopeTokenError::Unresolved)?
        {
            resident::ScopeFold::Value(raw) => Ok(ScopeToken::Token(
                model::RootVersion::law2(version).token(raw),
            )),
            resident::ScopeFold::Absent => Ok(ScopeToken::Absent),
        }
    }

    /// The law-2 workspace fingerprint of the resident tree (merkle-spec
    /// §4.2.3) — the raw 32 bytes behind the SERVED value: [`Self::root`] /
    /// [`Self::overlay_root`] spell exactly this fold as their law-2 token
    /// (§6.8, the one serving instrument).
    pub fn law2_fingerprint(&mut self) -> [u8; 32] {
        self.tree.fingerprint()
    }

    /// Monotonic identity of this `DomainCache` instance.
    #[must_use]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Current monotonic leaf-change sequence number.
    #[must_use]
    pub fn leaf_seq(&self) -> u64 {
        self.leaf_seq
    }

    /// Paths whose leaf digest was inserted, modified, or removed since
    /// `since_seq`, or `None` if the leaf-change log was reset or evicted past
    /// `since_seq`.
    #[must_use]
    pub fn changed_paths_since(&self, since_seq: u64) -> Option<Vec<PathBuf>> {
        if since_seq < self.leaf_log_floor {
            return None;
        }
        let mut out = Vec::new();
        for (seq, rel) in self.leaf_log.iter().rev() {
            if *seq <= since_seq {
                break;
            }
            out.push(rel.clone());
        }
        Some(out)
    }

    /// Live §4.4 collision keys, display-spelled — the loud lint's
    /// queryable face.
    #[must_use]
    pub fn collision_paths(&self) -> Vec<String> {
        self.tree.collision_paths()
    }

    /// Whether `dir` (empty path for the workspace root) is currently a
    /// directory node in the resident tree.
    #[must_use]
    pub fn has_dir_node(&self, dir: &Path) -> bool {
        self.tree.has_dir_node(dir)
    }

    /// Resident-tree instrument totals (probe surface).
    #[must_use]
    pub fn resident_stats(&self) -> resident::ResidentStats {
        self.tree.stats()
    }

    /// Bind the §6.3 stamp plane to a journal epoch: `instance` is the tree
    /// instance id (the workspace ring's B-01 epoch identity), `clock`
    /// answers that ring's current tip. From this call on, every tree
    /// advance stamps its touched chains with `clock() + 1`.
    ///
    /// Rebinding after an epoch change (idle-reap, restart) swaps the
    /// binding and keeps existing stamp values: stamps are max-only, so a
    /// dead epoch's leftovers can only read as "touched" against the young
    /// chain — the compare degrades to the content-fold floor and heals as
    /// the new chain grows past them. Nothing is reset, nothing false-passes.
    pub fn bind_stamps(&mut self, instance: &str, clock: StampClock) {
        self.stamps = Some(StampSource {
            instance: instance.to_owned(),
            clock,
        });
    }

    /// Unbind the §6.3 stamp plane: the bound epoch's ring died (idle-reap)
    /// and no live successor has rebound yet. A stamp must not answer
    /// across a reap — with the plane unbound every query degrades to the
    /// content-fold compare (the §7 restart/reap row) — and dropping the
    /// binding drops the clock closure, so the cache never keeps a reaped
    /// ring alive. Stamp values stay, exactly as on a rebind: max-only
    /// leftovers read "touched" against a young epoch's tokens.
    pub fn unbind_stamps(&mut self) {
        self.stamps = None;
    }

    /// The bound stamp epoch's tree instance id; `None` while the plane is
    /// unbound (nothing stamps, every query degrades).
    #[must_use]
    pub fn stamp_instance(&self) -> Option<&str> {
        self.stamps.as_ref().map(|s| s.instance.as_str())
    }

    /// The §6.3 fast-path fact for one scope against a stamp-bearing token:
    /// `Some(true)` — no journaled change beneath `scope` after the token's
    /// seq (untouched); `Some(false)` — the subtree moved (or a dead
    /// epoch's conservative leftover says so); `None` — stamps cannot
    /// answer: the plane is unbound, the token's instance is not the bound
    /// epoch (restart or reap — §7 row), or the path holds no current node
    /// or leaf (stamps never answer for the dead).
    ///
    /// A `Some(true)` is legal to ACT on only while the event stream can
    /// vouch for this cache (merkle-spec §6.3/§6.4: cookie barrier returned,
    /// dirty set applied, no collapse, [`Self::guard_currency`] trusted) —
    /// that vouch is the caller's fact. Everything else is the
    /// §6.2-governed extent refresh floor: re-derive, never trust a stamp.
    #[must_use]
    pub fn stamp_untouched(&self, instance: &str, seq: u64, scope: &Path) -> Option<bool> {
        let source = self.stamps.as_ref()?;
        if source.instance != instance {
            return None;
        }
        let stamp = self.tree.stamp_at(scope)?;
        Some(stamp <= seq)
    }

    /// Stamp one advanced leaf's ancestor chain, when the plane is bound
    /// (§6.3): `clock() + 1` — one past the journal tip at this instant. For
    /// a choke-point overlay that is exactly the seq the commit's frame
    /// allocates; for an unjournaled advance (feed apply) it is strictly
    /// greater than every token minted before the advance, so the compare
    /// can only degrade, never false-pass.
    fn stamp_advance(&mut self, rel: &Path) {
        let Some(seq) = self.stamps.as_ref().map(|s| (s.clock)() + 1) else {
            return;
        };
        self.tree.stamp_chain(rel, seq);
    }

    /// How many served-fold recomputes ([`Self::served_fold`], merkle-spec
    /// §6.8: the resident tree's incremental fold) this cache has run for
    /// its served root — advances only when the root advances, never per
    /// pass; each recompute costs the dirty vertices, never the corpus.
    #[must_use]
    pub fn served_folds(&self) -> u64 {
        self.served_folds
    }

    /// The §6.2 timestamp-granularity calibration this cache runs under —
    /// the probe's queryable face (the test matrix records it per backend).
    /// `None` until the first observation probes it.
    #[must_use]
    pub fn calibration(&self) -> Option<&stable::Calibration> {
        self.calibration.as_ref()
    }

    /// A handle on the shared feed-generation cell. The event-feed watcher
    /// clones this to advance generations and report loss; the observation
    /// path fences every byte read with the same cell.
    #[must_use]
    pub fn feed_gen(&self) -> stable::FeedGen {
        self.feed.clone()
    }

    /// Feed losses a new full observation still needs to absorb.
    #[must_use]
    pub fn pending_losses(&self) -> u64 {
        self.feed.losses().saturating_sub(self.acked_losses)
    }

    /// Guard currency as this cache can vouch for it (merkle-spec §6.2
    /// row 6): LOUD untrusted on no baseline, unknown capability
    /// (calibration unavailable), or unabsorbed event loss — never silent
    /// trust. A COMPLETED observation absorbs losses reported before it
    /// started (a full pass is the rescan ladder's own floor); calibration
    /// unavailability never heals within the workspace open.
    #[must_use]
    pub fn guard_currency(&self) -> stable::GuardCurrency {
        if self.scope_seen.is_none() {
            return stable::GuardCurrency::Untrusted {
                reason: "no observation has landed".to_owned(),
            };
        }
        if self.restored_unobserved {
            return stable::GuardCurrency::Untrusted {
                reason: "restored from a §6.5 checkpoint and no observation has landed since — \
                         the rows are a previous process's evidence and the event stream cannot \
                         vouch for the gap"
                    .to_owned(),
            };
        }
        if let Some(stable::Calibration::Unavailable { reason }) = &self.calibration {
            return stable::GuardCurrency::Untrusted {
                reason: reason.clone(),
            };
        }
        let losses = self.pending_losses();
        if losses > 0 {
            return stable::GuardCurrency::Untrusted {
                reason: format!(
                    "event loss reported ({losses} unabsorbed) — a full observation must re-baseline"
                ),
            };
        }
        stable::GuardCurrency::Trusted
    }

    /// Members re-read because the §6.2 watermark refused their record while
    /// their `StatKey` matched byte-for-byte — the trust close's own
    /// instrument (codex gate 17: key equality alone never passes).
    #[must_use]
    pub fn watermark_rereads(&self) -> u64 {
        self.watermark_rereads
    }

    /// Reads whose fd identity was still moving after the retry budget — a
    /// still-open in-place writer classified SUSPECT (§6.2 row 5); served
    /// that pass, recorded spoiled.
    #[must_use]
    pub fn suspect_reads(&self) -> u64 {
        self.suspect_reads
    }

    /// Reads whose event-generation fence caught a feed event landing inside
    /// the read bracket (§6.2 row 4); recorded spoiled.
    #[must_use]
    pub fn fenced_reads(&self) -> u64 {
        self.fenced_reads
    }

    /// Corpus observation passes attempted over this memo's life — the §7(d)
    /// quiet-workspace counter (codex gate 10): after baseline, a quiet
    /// workspace advances neither this nor [`member_stats`](Self::member_stats).
    #[must_use]
    pub fn sweeps(&self) -> u64 {
        self.sweeps
    }

    /// Member identities `stat`ed across all sweeps — the §7(d) counter
    /// pair's other half. Counted per member per completed identity pass.
    #[must_use]
    pub fn member_stats(&self) -> u64 {
        self.member_stats
    }

    /// The overlay's scope: the OBSERVED generation, refused when none has
    /// landed (composing an overlay against a fresher config read than the
    /// tree's own generation would mix two worlds).
    ///
    /// # Errors
    /// No observation has landed yet.
    pub fn overlay_scope(&self) -> io::Result<&domain::Scope> {
        self.scope_seen.as_ref().ok_or_else(|| {
            io::Error::other("overlay before any observation: the resident tree has no baseline")
        })
    }
}

/// Which walk law a cached observation runs under ([`DomainCache::observe`]).
///
/// The laws share the listing memo and the leaf memo; they differ only in what
/// a symlink means, how a moved member's bytes are read — exactly the
/// difference between [`hash_domain`]'s plain walk and the guarded walk of
/// [`guard::StepGuard`] — and what a member that vanishes mid-pass means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObserveLaw {
    /// The plain domain walk: symlinks are silently outside the domain, byte
    /// reads follow the ordinary read path ([`hash_domain`] semantics).
    Plain,
    /// [`Plain`](Self::Plain) over a tree other writers keep landing in: a
    /// directory or member that is gone when the pass comes to it is not part
    /// of the observation, exactly as a walk begun a moment later would find.
    Moving,
    /// The guarded walk: symlinks on non-dot, non-ignored paths are
    /// COLLECTED and handed back sorted for [`guard::StepGuard`] to judge —
    /// open records them as the world's shape, close refuses what appeared
    /// inside the window — and moved members are read `O_NOFOLLOW`, a link
    /// racing the walk refusing typed ([`guard::StepGuard`]'s law).
    Guarded,
}

/// One guarded observation of the domain, as the walk saw it: every member's
/// §12.2 leaf digest keyed by raw name bytes, plus the symlinked paths the
/// walk RECORDED (sorted, §9 display form). Links are reported to the caller
/// rather than refused at the observation (guard module docs § Symlinks):
/// [`guard::StepGuard`] records the open's links as the world's shape and
/// refuses only what appeared inside the window at close.
pub(crate) type ObservedDomain = (BTreeMap<Vec<u8>, [u8; 32]>, Vec<String>);

/// Why a cached observation refused — the crate-internal shape
/// [`guard::StepGuard`] maps onto [`guard::GuardError`]. The plain law only
/// ever constructs `Io`.
pub(crate) enum ObserveRefusal {
    /// Underlying I/O failure (config, listing, stat, or member read).
    Io(io::Error),
    /// Guarded law only: a link racing the walk's member reads (the
    /// walk→read race) — walk-listed links ride back in the observation's
    /// offender list instead, for [`guard::StepGuard`] to judge.
    Symlink {
        /// How many symlinked paths the walk met (≥ 1).
        count: usize,
        /// Workspace-relative forward-slash path of the first offender.
        first: String,
    },
    /// The domain config moved while the pass read the members.
    ScopeMoved,
    /// More than the caller's `max_movers` bound moved or vanished; refused
    /// before reading any mover's bytes.
    TooManyMovers,
}

impl From<io::Error> for ObserveRefusal {
    fn from(e: io::Error) -> Self {
        ObserveRefusal::Io(e)
    }
}

/// Split a scanned directory's entries into the files the domain admits, the
/// subdirectories worth descending, and — under the guarded law — the symlink
/// offenders. Plain classification applies the same two pruning rules
/// [`walk_domain_dir`] applies (dot-segment structurally outside the domain,
/// [`domain::Domain::prunes_dir`] where re-inclusion is impossible); the
/// guarded law replays [`guard`]'s strict walk over the remembered listing:
/// dot-prefixed entries of ANY kind are skipped first, a symlink at a path the
/// domain's own rules exclude is skipped ([`domain::Domain::skips_symlink`]),
/// and every other symlink is an offender.
fn classify(
    entries: &[DirEntryKind],
    rel_dir: &Path,
    domain: &domain::Domain,
    law: ObserveLaw,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<String>) {
    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    let mut offenders = Vec::new();
    for entry in entries {
        let rel = rel_dir.join(&entry.name);
        if law == ObserveLaw::Guarded && entry.name.to_string_lossy().starts_with('.') {
            continue; // strict law: dot paths are outside detection, any kind
        }
        if entry.is_dir {
            if entry.name.to_string_lossy().starts_with('.') {
                continue;
            }
            if domain.prunes_dir(&rel) {
                continue;
            }
            subdirs.push(rel);
        } else if law == ObserveLaw::Guarded && entry.is_symlink {
            if domain.skips_symlink(&rel) {
                continue;
            }
            offenders.push(display_name(hash_name(&rel)));
        } else if entry.is_file && domain.contains_in_walked_dir(&rel) {
            files.push(rel);
        }
    }
    (files, subdirs, offenders)
}

/// A plain-law [`ObserveRefusal`] back into the `io::Result` world. The plain
/// walk skips symlinks (matching [`hash_domain`]) so it never constructs the
/// symlink arm; the mapping still answers it typed rather than panicking.
fn plain_refusal(refusal: ObserveRefusal) -> io::Error {
    match refusal {
        ObserveRefusal::Io(e) => e,
        ObserveRefusal::Symlink { first, .. } => io::Error::other(format!(
            "symlink refusal on a plain observation (defect — the plain walk skips links): {first}"
        )),
        ObserveRefusal::ScopeMoved => io::Error::new(
            io::ErrorKind::WouldBlock,
            "the domain config kept moving under the observation; transient — retry",
        ),
        ObserveRefusal::TooManyMovers => io::Error::new(
            io::ErrorKind::WouldBlock,
            "more than the caller's mover bound changed during the observation",
        ),
    }
}

/// One moved member's bytes under the §6.2 stable-read law
/// ([`stable::read_settled`]: `O_NOFOLLOW`, fd identity fstatted before and
/// after the bytes — BOTH observation laws; spec §6.2 row 3 is
/// unconditional). What differs per law is the refusal spelling: plain reads
/// keep the corpus-scoped refusal shape ([`DomainCache::root`]'s law) — a
/// member swapped for a symlink between walk and read now refuses there
/// instead of being read through, strictly stricter; guarded reads spell a
/// link racing the walk as the symlink refusal ([`guard`]'s law).
fn read_member(
    root: &WorkspaceRoot,
    rel: &Path,
    law: ObserveLaw,
) -> Result<stable::SettledRead, ObserveRefusal> {
    let abs = root.0.join(rel);
    match stable::read_settled(&root.0, rel) {
        Ok(read) => Ok(read),
        Err(e) => match law {
            ObserveLaw::Plain | ObserveLaw::Moving => {
                Err(ObserveRefusal::Io(corpus_member_refusal(
                    e.kind(),
                    &display_name(hash_name(rel)),
                    format!("cannot be read ({e})"),
                )))
            }
            ObserveLaw::Guarded => {
                if fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink()) {
                    // The walk→read race mints for the ONE path it caught.
                    Err(ObserveRefusal::Symlink {
                        count: 1,
                        first: display_name(hash_name(rel)),
                    })
                } else {
                    Err(ObserveRefusal::Io(e))
                }
            }
        },
    }
}

/// A member [`DomainCache::observe`] must read: its memo row is absent, moved,
/// or inside the watermark's racy window.
struct Mover {
    rel: PathBuf,
    /// The key matched a memo row the watermark refused — the re-read is the
    /// trust close's own (`watermark_rereads`).
    key_matched: bool,
}

/// One mover's read, bytes already hashed and dropped.
struct MoverRead {
    /// The fd-true identity of the bytes hashed.
    key: StatKey,
    digest: [u8; 32],
    /// No still-open in-place writer was seen (§6.2 row 5).
    settled: bool,
    /// No feed event landed inside this read's own fence bracket (§6.2 row 4).
    fence_clean: bool,
}

/// One mover under the §6.2 stable-read law, its own fence bracket around
/// its own bytes. Shared by the serial and parallel arms of [`read_movers`].
fn read_mover(
    root: &WorkspaceRoot,
    rel: &Path,
    law: ObserveLaw,
    feed: &stable::FeedGen,
) -> Result<MoverRead, ObserveRefusal> {
    // The event-generation fence brackets the read (§6.2 row 4): a feed event
    // landing inside re-classifies the record as spoiled, never a torn
    // observation trusted.
    let bracket = feed.bracket();
    let read = read_member(root, rel, law)?;
    let fence_clean = feed.clean(bracket);
    Ok(MoverRead {
        key: read.key,
        digest: model::leaf_digest(&read.bytes),
        settled: read.settled,
        fence_clean,
    })
}

/// Read and hash every mover — serial below `floor`, else order-preserving
/// contiguous chunks on 2–4 scoped workers ([`read_and_digest_members`]'s
/// discipline and clamp: reads contend in the kernel under wider fan-out).
///
/// Returns the reads of the longest clean prefix in `movers` order, and the
/// first refusal in that order: each chunk stops at its own first refusal and
/// the merge stops at the earliest chunk's, so both match the serial loop
/// exactly. The stable-read law is per member and unchanged — every worker
/// brackets each read with the shared feed generation, as the serial loop
/// did. A worker panic resumes on the caller. Under [`ObserveLaw::Moving`] a
/// mover that is gone has no read and refuses nothing.
fn read_movers(
    root: &WorkspaceRoot,
    movers: &[Mover],
    law: ObserveLaw,
    feed: &stable::FeedGen,
    floor: usize,
) -> (Vec<(usize, MoverRead)>, Option<ObserveRefusal>) {
    let asker = &caller::asker();
    let read_chunk = |base: usize, chunk: &[Mover]| {
        let mut reads = Vec::with_capacity(chunk.len());
        for (offset, mover) in chunk.iter().enumerate() {
            if let Err(gone) = asker.check() {
                return (reads, Some(ObserveRefusal::Io(gone)));
            }
            match read_mover(root, &mover.rel, law, feed) {
                Ok(read) => reads.push((base + offset, read)),
                Err(ObserveRefusal::Io(e))
                    if law == ObserveLaw::Moving && e.kind() == io::ErrorKind::NotFound => {}
                Err(refusal) => return (reads, Some(refusal)),
            }
        }
        (reads, None)
    };
    if movers.is_empty() || movers.len() < floor {
        return read_chunk(0, movers);
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let chunk_size = movers.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = movers
            .chunks(chunk_size)
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let base = chunk_idx * chunk_size;
                scope.spawn(move || read_chunk(base, chunk))
            })
            .collect();
        let mut out = Vec::with_capacity(movers.len());
        let mut first = None;
        for handle in handles {
            match handle.join() {
                Ok((reads, refusal)) => {
                    if first.is_none() {
                        out.extend(reads);
                        first = refusal;
                    } else if matches!(&first, Some(ObserveRefusal::Io(err)) if is_caller_left(err))
                    {
                        out.extend(reads);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        (out, first)
    })
}

/// Open `rel` under `root` without following any symlink component BELOW
/// the root. The root itself opens as an ordinary directory (symlinks in its
/// own prefix are followed): the root is the caller's trust anchor — the
/// workspace crate hands every production root out canonical, and a fixture
/// root under macOS's `/var` → `/private/var` `$TMPDIR` is still the tree
/// the caller named. The law guards the CORPUS: from the root down the walk
/// is a directory-fd `openat` per component (`O_NOFOLLOW` on every step,
/// `O_DIRECTORY` on intermediates) — not `openat2`/`RESOLVE_NO_SYMLINKS` —
/// and a symlink at any of those components refuses (`ELOOP`, `ENOTDIR` on
/// Linux intermediates) instead of redirecting the read. Before 2026-08-22
/// the walk started at `/`, which refused every root whose prefix crossed a
/// symlink and turned a default-`$TMPDIR` mac red across the workspace (card
/// mac-devhost-snapshot-canonicalization). Shared by the strict walk
/// ([`guard`]) and the cached observation ([`DomainCache::observe`]).
///
/// `rel` must be relative; an absolute or prefixed `rel` is `InvalidInput`.
///
/// The open waits for nobody: a FIFO with no writer would hold the caller, and
/// the lock it reads under, for good. A pipe, a socket or a device is refused
/// with the `ENXIO` a socket's open answers.
///
/// # Errors
/// Returns an `io::Error` if any path component contains NUL, `rel` is not
/// relative, a component does not exist, a symlink is encountered along
/// `rel` (`ENOTDIR` for an intermediate symlink on Linux, `ELOOP` for a leaf
/// symlink or on Darwin), or `rel` is neither a file nor a directory (`ENXIO`).
#[cfg(unix)]
pub(crate) fn open_nofollow(root: &Path, rel: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    const INTERMEDIATE: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    const LEAF: libc::c_int =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

    fn openat_name(dirfd: libc::c_int, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
        let cname = CString::new(name).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
        })?;
        // SAFETY: `cname` is a NUL-terminated component. A non-negative fd is owned.
        let fd = unsafe { libc::openat(dirfd, cname.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    // The anchor: the root as the caller named it, followed like any path.
    let root_c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "root path contains NUL"))?;
    // SAFETY: `root_c` is a NUL-terminated path. A non-negative fd is owned.
    let fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut current = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut rest = rel.components().peekable();
    while let Some(comp) = rest.next() {
        let name: &[u8] = match comp {
            Component::CurDir => b".",
            Component::ParentDir => b"..",
            Component::Normal(n) => n.as_bytes(),
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the member path under a root must be relative",
                ));
            }
        };
        let is_leaf = rest.peek().is_none();
        let flags = if is_leaf { LEAF } else { INTERMEDIATE };
        current = match openat_name(current.as_raw_fd(), name, flags) {
            Ok(fd) => fd,
            Err(e) if is_leaf && e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                return Err(io::Error::from_raw_os_error(libc::ENXIO));
            }
            Err(e) => return Err(e),
        };
    }
    let file = File::from(current);
    let kind = file.metadata()?.file_type();
    if !kind.is_file() && !kind.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENXIO));
    }
    Ok(file)
}

/// Off unix there is no `O_NOFOLLOW`; the guarded walk has already refused
/// symlinks, so only the walk→read race is uncovered here.
///
/// # Errors
/// Propagates any error from [`File::open`].
#[cfg(not(unix))]
pub(crate) fn open_nofollow(root: &Path, rel: &Path) -> io::Result<File> {
    File::open(root.join(rel))
}

/// Read a workspace member without following any symlink below `root`.
///
/// Returns `Ok(None)` when the path is absent, hits a symlink along `rel`
/// (`ELOOP` or `ENOTDIR` on Unix), or names a pipe, a socket or a device
/// (`ENXIO`), which no walk lists as a member. Directories and unreadable files propagate
/// their `io::Error` (e.g. `EISDIR`, `EACCES`) so callers distinguish I/O
/// failures from absence.
///
/// # Errors
/// Propagates non-absence I/O errors (such as `EISDIR`, `EACCES`, or `EIO`).
pub fn read_member_nofollow(root: &Path, rel: &Path) -> io::Result<Option<Vec<u8>>> {
    Ok(read_member_keyed(root, rel)?.map(|(_, bytes)| bytes))
}

/// [`read_member_nofollow`], with the identity of the file the bytes came
/// from as it stood before the read: the path can name another by the time it
/// is opened.
///
/// # Errors
/// As [`read_member_nofollow`].
pub fn read_member_keyed(root: &Path, rel: &Path) -> io::Result<Option<(StatKey, Vec<u8>)>> {
    let mut file = match open_nofollow(root, rel) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ELOOP | libc::ENOTDIR | libc::ENXIO)
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let key = StatKey::of(&file.metadata()?);
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(Some((key, bytes)))
}

/// Members below this count take the serial stat loop — thread spawn only
/// pays for itself on big domains (floor carried from arm-A `c0d0c8ba`,
/// measured on this hardware class).
const PARALLEL_STAT_FLOOR: usize = 4096;

/// The widest the stat sweep fans out. On macOS the identities come from
/// `getattrlistbulk` ([`bulkstat`]), which stops gaining at four threads:
/// on an M1 Max a sweep of 222k members takes 244 ms on one, 96 ms on four
/// and 109 ms on eight.
const STAT_WORKERS: usize = if cfg!(target_os = "macos") { 4 } else { 8 };

/// Where one stat worker's member identities come from: `lstat` by path, and
/// on macOS first the member's whole directory in one bulk call
/// ([`bulkstat::dir_file_keys`]).
///
/// The worker walks its members in path order, so a directory's files arrive
/// together, parted only by the subtrees of its own subdirectories. The
/// listings of the directories above the current member are kept on a stack
/// and dropped once the walk leaves them, so each directory is asked once per
/// worker. A member its directory's listing does not answer — gone since the
/// walk, no longer a regular file, the directory unreadable — is statted by
/// path, which words the refusal exactly as before.
struct IdentitySource<'a> {
    root: &'a Path,
    #[cfg(target_os = "macos")]
    dirs: Vec<DirKeys>,
}

/// One directory on an [`IdentitySource`]'s stack: its workspace-relative
/// path bytes and its regular files' keys by name, `None` when the bulk
/// listing failed.
#[cfg(target_os = "macos")]
type DirKeys = (Vec<u8>, Option<std::collections::HashMap<Vec<u8>, StatKey>>);

impl<'a> IdentitySource<'a> {
    fn new(root: &'a Path) -> Self {
        IdentitySource {
            root,
            #[cfg(target_os = "macos")]
            dirs: Vec::new(),
        }
    }

    /// The identity of the member at `rel`, `None` when nothing is there.
    fn key(&mut self, rel: &Path) -> io::Result<Option<StatKey>> {
        #[cfg(target_os = "macos")]
        if let Some(key) = self.bulk_key(rel) {
            return Ok(Some(key));
        }
        StatKey::of_path(&self.root.join(rel))
    }

    #[cfg(target_os = "macos")]
    fn bulk_key(&mut self, rel: &Path) -> Option<StatKey> {
        let bytes = rel.as_os_str().as_bytes();
        let (dir, name) = match bytes.iter().rposition(|b| *b == b'/') {
            Some(cut) => (&bytes[..cut], &bytes[cut + 1..]),
            None => (&bytes[..0], bytes),
        };
        let above = |top: &[u8]| {
            top.is_empty()
                || dir == top
                || (dir.len() > top.len() && dir.starts_with(top) && dir[top.len()] == b'/')
        };
        while self.dirs.last().is_some_and(|(top, _)| !above(top)) {
            self.dirs.pop();
        }
        if self
            .dirs
            .last()
            .is_none_or(|(top, _)| top.as_slice() != dir)
        {
            let abs = if dir.is_empty() {
                self.root.to_path_buf()
            } else {
                self.root.join(std::ffi::OsStr::from_bytes(dir))
            };
            self.dirs
                .push((dir.to_vec(), bulkstat::dir_file_keys(&abs).ok()));
        }
        self.dirs.last()?.1.as_ref()?.get(name).copied()
    }
}

/// Every member's [`StatKey`] in `rels` order — the currency pass's stat
/// sweep, parallel in ORDER-PRESERVING contiguous chunks at or above `floor`
/// (ported from arm-A `c0d0c8ba`, re-derived on this memo's fold).
///
/// Each scoped worker owns one contiguous chunk of the sorted `rels`; the
/// merge walks chunks in spawn order, so both the row order and the FIRST
/// refusal are identical to the serial loop's: the member named is the first
/// failing one in sorted order, never whichever worker lost a race. The fold
/// itself cannot see the difference either way — the digests land in ordered
/// maps — so parallelism here moves wall time and nothing else. A vanished
/// member refuses corpus-scoped, naming itself, exactly as the serial loop
/// did.
fn member_identities(
    root: &Path,
    rels: &[PathBuf],
    floor: usize,
) -> io::Result<Vec<(PathBuf, StatKey)>> {
    identities(root, rels, floor, false)
}

/// [`member_identities`] of the members still there: a vanished one is left
/// out ([`ObserveLaw::Moving`]).
fn present_identities(
    root: &Path,
    rels: &[PathBuf],
    floor: usize,
) -> io::Result<Vec<(PathBuf, StatKey)>> {
    identities(root, rels, floor, true)
}

fn identities(
    root: &Path,
    rels: &[PathBuf],
    floor: usize,
    skip_gone: bool,
) -> io::Result<Vec<(PathBuf, StatKey)>> {
    let asker = caller::asker();
    let identities_of = |chunk: &[PathBuf]| -> io::Result<Vec<(PathBuf, StatKey)>> {
        let mut source = IdentitySource::new(root);
        chunk
            .iter()
            .filter_map(|rel| {
                if let Err(gone) = asker.check() {
                    return Some(Err(gone));
                }
                match source.key(rel) {
                    Ok(Some(key)) => Some(Ok((rel.clone(), key))),
                    Ok(None) if skip_gone => None,
                    // Walked a moment ago and gone now: a corpus-scoped refusal
                    // names its member, like every other one here.
                    Ok(None) => Some(Err(corpus_member_refusal(
                        io::ErrorKind::NotFound,
                        &display_name(hash_name(rel)),
                        "vanished between the domain walk and its stat".to_owned(),
                    ))),
                    // A stat that FAILS names its member for the same reason the
                    // vanished arm above does: the sweep runs over the whole domain,
                    // so an unnamed errno here indicts every file at once.
                    Err(e) => Some(Err(corpus_listing_refusal(&e, rel, "cannot be identified"))),
                }
            })
            .collect()
    };
    if rels.is_empty() || rels.len() < floor {
        return identities_of(rels);
    }
    let workers =
        std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, STAT_WORKERS));
    let chunk = rels.len().div_ceil(workers);
    let mut rows: Vec<io::Result<Vec<(PathBuf, StatKey)>>> = Vec::new();
    std::thread::scope(|scope| {
        let identities_of = &identities_of;
        let handles: Vec<_> = rels
            .chunks(chunk)
            .map(|c| scope.spawn(move || identities_of(c)))
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(chunk_rows) => rows.push(chunk_rows),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    let mut out = Vec::with_capacity(rels.len());
    for chunk_rows in rows {
        out.extend(chunk_rows?);
    }
    Ok(out)
}

/// The domain files of a workspace as `(workspace-relative path, raw bytes)`
/// pairs — the shape [`domain_snapshot`] returns and [`build_corpus`] consumes.
pub type DomainFiles = Vec<(String, Vec<u8>)>;

/// Full corpus folds run by [`domain_snapshot`] in this process.
static FOLD_COUNT: AtomicU64 = AtomicU64::new(0);

/// How many full-corpus folds [`domain_snapshot`] has run in this process.
///
/// An instrument, not a cache — it counts folds, it never skips one, so a
/// host's per-request fold budget is assertable rather than timed.
///
/// Process-global and monotonic: read it before and after the work under test
/// and assert the difference. Tests asserting exact counts must not run
/// concurrently with other folding work in the same process.
#[must_use]
pub fn fold_count() -> u64 {
    FOLD_COUNT.load(Ordering::Relaxed)
}

/// The §12 hash-domain snapshot: every SERVABLE domain file's bytes (as
/// `(workspace-relative path, raw bytes)`) plus the corpus [`model::MerkleRoot`]
/// folded over the WHOLE domain — one read, one fold, so a consumer parses
/// the same bytes the root describes and the answer cannot drift from its stamp.
///
/// **Name truthfulness (merkle-spec §4/§9):** the fold carries each member's
/// raw name bytes ([`hash_name`]) — never a lossy decode, never a separator
/// rewrite. A member whose NAME is not valid UTF-8 enters the root with its
/// exact bytes yet does not appear in the returned files: wire paths are UTF-8,
/// so such a member is integrity-covered but unservable — the §3 analog of
/// non-UTF-8 CONTENT (hashed, serves no spans). On any corpus this engine can
/// serve at all, the two sets coincide and the name conversion is identity.
///
/// This is the CHEAP half of a resident rebuild: it reads and folds but does
/// not parse. The daemon uses the returned root as the corpus content hash —
/// the warm-engine reuse key. Pass the returned files to [`build_corpus`] for
/// the parse (they are the same bytes the root folded — no second read).
///
/// # Errors
/// I/O failure loading the domain config, traversing the root, or reading a file.
pub fn domain_snapshot(root: &WorkspaceRoot) -> io::Result<(DomainFiles, model::MerkleRoot)> {
    let (files, _leaves, folded) = domain_snapshot_with_leaves(root)?;
    Ok((files, folded))
}

/// The flat build of the workspace root: hash-law 2 (radix-256) over these
/// already-hashed leaves, from scratch. There is no dual-law window. Since
/// merkle-spec §6.8 the SERVE path derives from the resident fold instead
/// ([`DomainCache::overlay_root`]); this build survives in the serve path's
/// three flat-build roles — the cold observation, an incremental pass's
/// divergence tail, and the equivalence gate's oracle — plus the run-plane
/// bracket instrument ([`DomainLeaves::root`]), out of §6.7 scope.
#[must_use]
pub fn served_root(leaves: &[(&[u8], [u8; 32])], domain: u32) -> model::MerkleRoot {
    let mut tree = resident::ResidentTree::new();
    for (name, digest) in leaves {
        tree.set_leaf(Path::new(std::ffi::OsStr::from_bytes(name)), *digest);
    }
    model::RootVersion::law2(domain).token(tree.fingerprint())
}

fn try_served_root(leaves: &[(&[u8], [u8; 32])], domain: u32) -> io::Result<model::MerkleRoot> {
    let asker = caller::asker();
    asker.check()?;
    let mut tree = resident::ResidentTree::new();
    for (i, (name, digest)) in leaves.iter().enumerate() {
        if i.is_multiple_of(64) {
            asker.check()?;
        }
        tree.set_leaf(Path::new(std::ffi::OsStr::from_bytes(name)), *digest);
    }
    let fp = tree.try_fingerprint(&asker)?;
    Ok(model::RootVersion::law2(domain).token(fp))
}

/// True iff `rel` walks strictly through regular directories under `canonical`
/// to a regular file (no `..`, no leading root, no symlink component).
#[must_use]
pub fn regular_file_without_symlinks(canonical: &Path, rel: &Path) -> bool {
    let mut cursor = canonical.to_path_buf();
    let mut components = rel.components().peekable();
    if components.peek().is_none() {
        return false;
    }
    while let Some(comp) = components.next() {
        let std::path::Component::Normal(seg) = comp else {
            return false;
        };
        cursor.push(seg);
        let Ok(meta) = fs::symlink_metadata(&cursor) else {
            return false;
        };
        let is_last = components.peek().is_none();
        if is_last {
            if !meta.file_type().is_file() {
                return false;
            }
        } else if !meta.file_type().is_dir() {
            return false;
        }
    }
    true
}

/// True iff the hash-domain tree holds a leaf at `rel` under `root`: `rel` is
/// admitted by `domain` (md-only, no dot-segment, no pruned ancestor
/// directory, not ignored) and walks strictly through real directories to a
/// regular file (no symlink component).
///
/// The one owner for every door asking whether a path enters the merkle tree.
#[must_use]
pub fn tree_holds_file(root: &WorkspaceRoot, domain: &domain::Domain, rel: &Path) -> bool {
    domain.contains(rel) && regular_file_without_symlinks(&root.0, rel)
}

/// Observation watermark captured before pre-reading guarded files
/// (merkle-spec §6.2). `None` when the workspace probe could not be touched,
/// which spoils every pre-read under it so the commit hold re-reads live bytes
/// (never silent trust).
#[derive(Debug, Clone, Copy)]
pub struct GuardedWatermark(Option<stable::FsStamp>);

/// One guarded file read taken before the commit hold, carrying its fd-true
/// identity, leaf digest, and observation watermark so
/// [`DomainCache::trusts_guarded_read`] can enforce the §6.2 racy-timestamp
/// close under the hold.
#[derive(Debug, Clone)]
pub struct GuardedLeafRead {
    key: StatKey,
    digest: [u8; 32],
    seen: Option<stable::FsStamp>,
}

impl GuardedLeafRead {
    /// The leaf digest computed from the settled bytes.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// The fd-true [`StatKey`] observed when the leaf was read.
    #[must_use]
    pub fn key(&self) -> StatKey {
        self.key
    }

    /// Whether the read settled with a valid observation watermark.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.seen.is_some()
    }
}

/// Capture one §6.2 observation watermark for a pre-hold pass over guarded
/// files. Failure yields a spoiled watermark (never silent trust).
#[must_use]
pub fn guarded_watermark(root: &WorkspaceRoot) -> GuardedWatermark {
    GuardedWatermark(stable::watermark(&stable::meridian_dir(root)).ok())
}

/// Read one guarded member file before the commit hold under the §6.2
/// stable-read protocol (`O_NOFOLLOW`, `fstat` before and after bytes, retry
/// while identity moves mid-read). An unsettled read is spoiled (`seen: None`)
/// so the hold always re-reads live bytes.
///
/// # Errors
/// Any open, read, or fstat failure from [`stable::read_settled`].
pub fn read_guarded_leaf(
    root: &WorkspaceRoot,
    rel: &Path,
    watermark: GuardedWatermark,
) -> io::Result<GuardedLeafRead> {
    let settled = stable::read_settled(&root.0, rel)?;
    let digest = model::leaf_digest(&settled.bytes);
    let seen = settled.settled.then_some(watermark.0).flatten();
    Ok(GuardedLeafRead {
        key: settled.key,
        digest,
        seen,
    })
}

/// Outcome of probing a normalized relative file scope on disk without
/// following symlinks.
enum DiskFileProbe {
    /// Every ancestor is a real directory and the leaf is a regular file.
    Regular,
    /// Every existing ancestor is a real directory and a component is `NotFound`.
    Missing,
}

/// Probe `segments` under `root` via `symlink_metadata` without following any
/// symlink. Returns `None` when the workspace root is absent/non-dir, any
/// interior component is not a real directory, the leaf is not a regular file
/// (e.g., a folder scope or symlink), or an unexpected metadata error occurs.
fn probe_file_scope_on_disk(root: &Path, segments: &[&std::ffi::OsStr]) -> Option<DiskFileProbe> {
    let (&leaf_seg, interior) = segments.split_last()?;
    if !fs::metadata(root).ok()?.is_dir() {
        return None;
    }
    let mut cursor = root.to_path_buf();
    for seg in interior {
        cursor.push(seg);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(DiskFileProbe::Missing),
            Ok(_) | Err(_) => return None,
        }
    }
    cursor.push(leaf_seg);
    match fs::symlink_metadata(&cursor) {
        Ok(meta) if meta.file_type().is_file() => Some(DiskFileProbe::Regular),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(DiskFileProbe::Missing),
        Ok(_) | Err(_) => None,
    }
}

/// Mint a file-scope §5.4 premise token directly from the named record and the
/// workspace's domain config on disk, without borrowing the workspace memo
/// ([`DomainCache`]) or walking the corpus (ruling C1, Unit 4).
///
/// The minted token uses the exact same `(law-2, domain.version())` and
/// [`model::leaf_digest`] law as [`DomainCache::scope_token`], so the result is
/// byte-identical for every eligible file scope.
///
/// Returns:
/// - `Ok(Some(ScopeToken::Token(tok)))` when `scope` is a normalized relative
///   path through real directories (no symlinks) to a regular file in the hash
///   domain;
/// - `Ok(Some(ScopeToken::Absent))` when `scope` is a normalized relative path
///   through real directories to a regular file outside the hash domain, or
///   when an in-domain markdown path has every existing prefix a real directory
///   and a missing component (`NotFound`);
/// - `Ok(None)` when `scope` is not eligible for the file-only path (empty/root
///   scope, directory/folder scope, escaping or non-normalized path, symlink
///   ancestor or leaf, kind-conflict file prefix, unreadable directory, or
///   case-folded spelling on case-insensitive filesystems) — the caller falls
///   through to the whole-tree [`DomainCache::scope_token`] path.
///
/// # Errors
/// I/O failure loading the domain config (including dual-config ambiguity) or
/// reading an eligible regular member file itself.
pub fn file_scope_token(root: &WorkspaceRoot, scope: &Path) -> io::Result<Option<ScopeToken>> {
    let raw = hash_name(scope);
    if raw.is_empty()
        || raw.starts_with(b"/")
        || raw.ends_with(b"/")
        || raw.windows(2).any(|w| w == b"//")
    {
        return Ok(None);
    }
    let mut segments: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in scope.components() {
        match comp {
            std::path::Component::Normal(seg) => segments.push(seg),
            _ => return Ok(None),
        }
    }
    let Some(probe) = probe_file_scope_on_disk(&root.0, &segments) else {
        return Ok(None);
    };

    let domain = domain::Domain::load(root)?;
    let in_domain = domain.contains(scope);

    match probe {
        DiskFileProbe::Missing => {
            return Ok(in_domain.then_some(ScopeToken::Absent));
        }
        DiskFileProbe::Regular => {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                let Ok(canon_root) = fs::canonicalize(&root.0) else {
                    return Ok(None);
                };
                let Ok(canon_file) = fs::canonicalize(root.0.join(scope)) else {
                    return Ok(None);
                };
                if canon_file != canon_root.join(scope) {
                    return Ok(None);
                }
            }
        }
    }

    if !in_domain {
        return Ok(Some(ScopeToken::Absent));
    }

    let read = match stable::read_settled(&root.0, scope) {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR | libc::ENXIO)
            ) =>
        {
            return Ok(None);
        }
        Err(e) => {
            return Err(corpus_member_refusal(
                e.kind(),
                &display_name(hash_name(scope)),
                format!("cannot be read ({e})"),
            ));
        }
    };

    let digest = model::leaf_digest(&read.bytes);
    let token = model::RootVersion::law2(domain.version()).token(digest);
    Ok(Some(ScopeToken::Token(token)))
}

/// [`domain_snapshot`] with the per-member leaf set alongside the fold — the
/// form a resident engine records so a later incremental pass
/// ([`update_corpus`]) has a delta baseline. Same walk, same read, same fold;
/// the leaves are the very digests the returned root folded.
///
/// # Errors
/// I/O failure loading the domain config, traversing the root, or reading a file.
pub fn domain_snapshot_with_leaves(
    root: &WorkspaceRoot,
) -> io::Result<(DomainFiles, model::Leaves, model::MerkleRoot)> {
    let listed = snapshot_listing(root, None)?;
    Ok((listed.files, listed.leaves, listed.root))
}

/// [`domain_snapshot`] with the scope it was taken under: the one its member
/// set and its root come from, never a second read of the config.
///
/// # Errors
/// As [`domain_snapshot`].
pub fn domain_snapshot_scoped(
    root: &WorkspaceRoot,
) -> io::Result<(DomainFiles, model::MerkleRoot, domain::Scope)> {
    let listed = snapshot_listing(root, None)?;
    Ok((listed.files, listed.root, listed.scope))
}

/// [`domain_snapshot`] plus every markdown file under the root the domain does
/// NOT carry, sorted by path — listed by the snapshot's own walk, which
/// otherwise steps over them. A caller that owes both the corpus and the
/// excluded population (the domain-excluded note, the out-of-domain pin
/// holders) takes this instead of walking the tree again for each.
///
/// # Errors
/// As [`domain_snapshot`]. An excluded directory that will not list is not an
/// error: it contributes nothing.
pub fn domain_snapshot_with_excluded(
    root: &WorkspaceRoot,
) -> io::Result<(DomainFiles, model::MerkleRoot, Vec<ExcludedMarkdown>)> {
    let mut excluded = Vec::new();
    let ListedSnapshot {
        files,
        root: folded,
        ..
    } = snapshot_listing(root, Some(&mut excluded))?;
    excluded.sort();
    Ok((files, folded, excluded))
}

/// Like [`domain_snapshot_with_excluded`], using an explicit [`domain::Domain`]
/// rather than loading the worktree's config from disk (for example, assessing
/// a git-staged interval whose domain config diverges from the worktree).
///
/// # Errors
/// I/O failure traversing the root or reading a member.
pub fn domain_snapshot_with_excluded_under(
    root: &WorkspaceRoot,
    domain: &domain::Domain,
) -> io::Result<(DomainFiles, model::MerkleRoot, Vec<ExcludedMarkdown>)> {
    let mut excluded = Vec::new();
    let mut rels = Vec::new();
    walk_domain_dir(
        &root.0,
        &PathBuf::new(),
        domain,
        &mut rels,
        Some(&mut excluded),
    )?;
    rels.sort();
    excluded.sort();
    let members = read_and_digest_members(root, &rels, PARALLEL_READ_FLOOR)?;
    caller::check()?;
    let leaves: model::Leaves = rels
        .iter()
        .cloned()
        .zip(members.iter().map(|(_, digest)| *digest))
        .collect();
    let files = rels
        .iter()
        .zip(members)
        .filter_map(|(rel, (bytes, _))| Some((rel.to_str()?.to_owned(), bytes)))
        .collect();
    let leaf_refs: Vec<(&[u8], [u8; 32])> =
        leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
    let folded = try_served_root(&leaf_refs, domain.version())?;
    Ok((files, folded, excluded))
}

/// The markdown under the root the hash domain does not carry, as
/// [`domain_snapshot_with_excluded`] lists it, sorted — from the walk alone:
/// no member is read.
///
/// # Errors
/// I/O failure loading the domain config or traversing the root.
pub fn excluded_markdown(root: &WorkspaceRoot) -> io::Result<Vec<ExcludedMarkdown>> {
    let domain = domain::Domain::load(root)?;
    let mut excluded = Vec::new();
    walk_domain_dir(
        &root.0,
        &PathBuf::new(),
        &domain,
        &mut Vec::new(),
        Some(&mut excluded),
    )?;
    excluded.sort();
    Ok(excluded)
}

/// What [`snapshot_listing`] read: the members' bytes and leaves, the root they
/// fold to, and the scope that made them the members.
struct ListedSnapshot {
    files: DomainFiles,
    leaves: model::Leaves,
    root: model::MerkleRoot,
    scope: domain::Scope,
}

fn snapshot_listing(
    root: &WorkspaceRoot,
    excluded: Option<&mut Vec<ExcludedMarkdown>>,
) -> io::Result<ListedSnapshot> {
    FOLD_COUNT.fetch_add(1, Ordering::Relaxed);
    // The three phases a timing reader acts on (`run-plane.md` § Timing
    // phases). They are emitted HERE, not at a door, because every caller of
    // this function pays them — the corpus fold does not care who asked.
    let whole = timing::phase("snapshot");
    let walk = timing::phase("snapshot.walk");
    let scope = domain::Scope::load(root)?;
    let mut rels = Vec::new();
    walk_domain_dir(&root.0, &PathBuf::new(), &scope.domain, &mut rels, excluded)?;
    rels.sort();
    walk.stop();
    let read = timing::phase("snapshot.read");
    let members = read_and_digest_members(root, &rels, PARALLEL_READ_FLOOR)?;
    read.stop();
    caller::check()?;
    let fold = timing::phase("snapshot.fold");
    let digests = members.iter().map(|(_, digest)| *digest);
    let leaves: model::Leaves = rels.iter().cloned().zip(digests).collect();
    let files = rels
        .iter()
        .zip(members)
        .filter_map(|(rel, (bytes, _))| Some((rel.to_str()?.to_owned(), bytes)))
        .collect();
    let leaf_refs: Vec<(&[u8], [u8; 32])> =
        leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
    let folded = try_served_root(&leaf_refs, scope.domain.version())?;
    fold.stop();
    whole.stop();
    Ok(ListedSnapshot {
        files,
        leaves,
        root: folded,
        scope,
    })
}

/// [`domain_snapshot_with_leaves`] that holds one member's bytes at a time:
/// each member is read and digested in walk order and handed to `each`
/// (workspace-relative path, bytes, leaf digest) before the next is read.
/// Returns the fold and the scope it was taken under. A host that retains bytes
/// elsewhere (merkle-spec §6.4, watcher priming under a retention provider)
/// takes this instead of the parallel read, which holds every member at once.
///
/// # Errors
/// As [`domain_snapshot_with_leaves`], or the first error `each` returns;
/// nothing after it is read.
pub fn domain_snapshot_streamed(
    root: &WorkspaceRoot,
    mut each: impl FnMut(&Path, Vec<u8>, [u8; 32]) -> io::Result<()>,
) -> io::Result<(model::MerkleRoot, domain::Scope)> {
    FOLD_COUNT.fetch_add(1, Ordering::Relaxed);
    let whole = timing::phase("snapshot");
    let walk = timing::phase("snapshot.walk");
    let scope = domain::Scope::load(root)?;
    let rels = hash_domain(root, &scope.domain)?;
    walk.stop();
    let read = timing::phase("snapshot.read");
    let asker = caller::asker();
    let mut leaves: BTreeMap<PathBuf, [u8; 32]> = BTreeMap::new();
    for rel in rels {
        asker.check()?;
        let (bytes, digest) = read_and_digest_member(root, &rel)?;
        each(&rel, bytes, digest)?;
        leaves.insert(rel, digest);
    }
    read.stop();
    asker.check()?;
    let fold = timing::phase("snapshot.fold");
    let leaf_refs: Vec<(&[u8], [u8; 32])> =
        leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
    let folded = try_served_root(&leaf_refs, scope.domain.version())?;
    fold.stop();
    whole.stop();
    Ok((folded, scope))
}

/// What [`domain_snapshot_kept`] read.
#[derive(Debug)]
pub struct KeptSnapshot {
    /// Every member's leaf digest.
    pub leaves: BTreeMap<PathBuf, [u8; 32]>,
    /// The bytes of the members the caller kept, in path order.
    pub kept: Vec<(PathBuf, Vec<u8>)>,
    /// The fold, as [`domain_snapshot`] returns it.
    pub root: model::MerkleRoot,
    /// The scope the member set and the fold were taken under.
    pub scope: domain::Scope,
}

/// [`domain_snapshot`] that holds the bytes of the members `keep` answers
/// `true` for (workspace-relative path, leaf digest, byte length) and drops
/// every other member's as soon as its digest exists. A caller comparing a
/// tree with leaves it already has reads the whole tree and keeps the
/// difference. `keep` is asked from the sweep's worker threads.
///
/// # Errors
/// As [`domain_snapshot`].
pub fn domain_snapshot_kept(
    root: &WorkspaceRoot,
    keep: impl Fn(&Path, &[u8; 32], usize) -> bool + Sync,
) -> io::Result<KeptSnapshot> {
    FOLD_COUNT.fetch_add(1, Ordering::Relaxed);
    let whole = timing::phase("snapshot");
    let walk = timing::phase("snapshot.walk");
    let scope = domain::Scope::load(root)?;
    let rels = hash_domain(root, &scope.domain)?;
    walk.stop();
    let read = timing::phase("snapshot.read");
    let members = sweep_members(&rels, PARALLEL_READ_FLOOR, |rel| {
        let (bytes, digest) = read_and_digest_member(root, rel)?;
        Ok((digest, keep(rel, &digest, bytes.len()).then_some(bytes)))
    })?;
    read.stop();
    let fold = timing::phase("snapshot.fold");
    let mut leaves = BTreeMap::new();
    let mut kept = Vec::new();
    for (rel, (digest, bytes)) in rels.into_iter().zip(members) {
        if let Some(bytes) = bytes {
            kept.push((rel.clone(), bytes));
        }
        leaves.insert(rel, digest);
    }
    let leaf_refs: Vec<(&[u8], [u8; 32])> =
        leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
    let folded = served_root(&leaf_refs, scope.domain.version());
    fold.stop();
    whole.stop();
    Ok(KeptSnapshot {
        leaves,
        kept,
        root: folded,
        scope,
    })
}

/// One domain observation's leaves — `raw name bytes → §12.2 leaf digest` —
/// foldable ([`DomainLeaves::root`]) and overlayable
/// ([`DomainLeaves::overlay`]). The overlay is how a caller that KNOWS the
/// one member a commit changed folds the post-commit root without a second
/// sweep: replace that member's leaf, refold. The result is byte-identical
/// to what [`domain_snapshot`] would fold over the post-commit tree, and
/// more computed than a re-read — a foreign write racing the commit never
/// silently enters the folded baseline.
#[derive(Debug)]
pub struct DomainLeaves {
    leaves: BTreeMap<Vec<u8>, [u8; 32]>,
    domain: domain::Domain,
}

impl DomainLeaves {
    /// The served root of these leaves (same encoding as [`domain_snapshot`]).
    #[must_use]
    pub fn root(&self) -> model::MerkleRoot {
        let refs: Vec<(&[u8], [u8; 32])> = self
            .leaves
            .iter()
            .map(|(n, d)| (n.as_slice(), *d))
            .collect();
        served_root(&refs, self.domain.version())
    }

    /// Replace (or insert) one member's leaf digest. A path outside the hash
    /// domain is ignored — the fold never grows a member the domain walk
    /// would not serve (the same filter [`guard::StepGuard::close`] applies
    /// to governed edits).
    pub fn overlay(&mut self, rel: &Path, digest: [u8; 32]) {
        if self.domain.contains(rel) {
            self.leaves.insert(hash_name(rel).to_vec(), digest);
        }
    }
}

/// The domain's current leaves with bytes read only for members whose stat
/// identity moved — [`domain_snapshot`]'s observation served through a
/// caller-held [`digestmemo::DigestMemo`]. An unmoved member reuses its
/// recorded [`model::leaf_digest`]; a moved one is re-read through the same
/// leaf law. Walk semantics are the domain walk's (dot-dirs pruned at
/// descent, symlinks silently skipped); a caller needing the guarded walk
/// uses [`guard::StepGuard`].
///
/// Not counted by [`fold_count`], which counts FULL folds — the number the
/// registry's quiet-cycle gates budget.
///
/// # Errors
/// I/O failure loading the domain config, traversing the root, `stat`ing a
/// member, or reading a member whose identity moved.
pub fn domain_leaves_memoized(
    root: &WorkspaceRoot,
    memo: &mut digestmemo::DigestMemo,
) -> io::Result<DomainLeaves> {
    let domain = domain::Domain::load(root)?;
    let rels = hash_domain(root, &domain)?;
    let identities = member_identities(&root.0, &rels, PARALLEL_STAT_FLOOR)?;
    let mut leaves: BTreeMap<Vec<u8>, [u8; 32]> = BTreeMap::new();
    let mut misses: Vec<(PathBuf, StatKey)> = Vec::new();
    for (rel, key) in identities {
        if let Some(digest) = memo.lookup(&rel, &key) {
            leaves.insert(hash_name(&rel).to_vec(), digest);
        } else {
            misses.push((rel, key));
        }
    }
    let miss_rels: Vec<PathBuf> = misses.iter().map(|(rel, _)| rel.clone()).collect();
    let read = read_and_digest_members(root, &miss_rels, PARALLEL_READ_FLOOR)?;
    for ((rel, key), (_, digest)) in misses.into_iter().zip(read) {
        leaves.insert(hash_name(&rel).to_vec(), digest);
        memo.record(rel, key, digest);
    }
    Ok(DomainLeaves { leaves, domain })
}

/// Below this member count the read+digest sweep stays serial: a fold that
/// small finishes before threads would pay for themselves. Reads move bytes
/// (unlike [`PARALLEL_STAT_FLOOR`]'s stats), so the floor sits much lower.
const PARALLEL_READ_FLOOR: usize = 64;

/// One member's leaf digest with the bytes DROPPED at the end of this call —
/// the fold-only half of [`read_and_digest_member`], refusal-shaped
/// identically (same [`corpus_member_refusal`], same name, same order), so a
/// fold-only caller cannot see a different corpus or a different first
/// refusal than a snapshotting one.
fn digest_member(root: &WorkspaceRoot, rel: &Path) -> io::Result<[u8; 32]> {
    read_and_digest_member(root, rel).map(|(_, digest)| digest)
}

/// The fold-only sweep: [`read_and_digest_members`]'s discipline (same floor,
/// same chunking, same worker clamp, same first-refusal merge) with each
/// member's bytes released as soon as its digest exists.
///
/// Peak residency is therefore O(workers x largest member) instead of O(whole
/// corpus). That is the entire point — see [`domain_fold`].
fn digest_members(
    root: &WorkspaceRoot,
    rels: &[PathBuf],
    floor: usize,
) -> io::Result<Vec<[u8; 32]>> {
    sweep_members(rels, floor, |rel| digest_member(root, rel))
}

/// The §12 hash-domain fold ALONE: the same walk, the same per-member leaf
/// digest and the same root [`domain_snapshot`] returns — without allocating
/// the [`DomainFiles`] the run plane immediately drops.
///
/// **Value identity is the contract.** This is `domain_snapshot(root).1` for
/// every root: same [`domain::Domain`] load, same [`hash_domain`] walk, same
/// [`model::leaf_digest`] per member, same [`hash_name`] leaf keys in the same
/// `BTreeMap` order, same [`served_root`] fold at the same domain version.
/// The only difference is that no member's bytes outlive its digest.
///
/// **Why it exists.** Every run-plane caller of [`domain_snapshot`] writes
/// `let (_, folded) = …` — the token is the whole answer and the corpus bytes
/// are dead on arrival. On a 37 800-member / 212 MiB root that discarded
/// allocation is ~260 MB of peak RSS and the `snapshot.fold` phase's collect
/// half, paid by every effectful run.
///
/// It emits the SAME `snapshot{,.walk,.read,.fold}` timing phases: a fold is a
/// fold, and a reader comparing a run before and after this call site changed
/// must be comparing the same named quantities (`run-plane.md` § Timing
/// phases).
///
/// # Errors
/// I/O failure loading the domain config, traversing the root, or reading a
/// member — the same refusals, in the same order, as [`domain_snapshot`].
pub fn domain_fold(root: &WorkspaceRoot) -> io::Result<model::MerkleRoot> {
    FOLD_COUNT.fetch_add(1, Ordering::Relaxed);
    let whole = timing::phase("snapshot");
    let walk = timing::phase("snapshot.walk");
    let domain = domain::Domain::load(root)?;
    let rels = hash_domain(root, &domain)?;
    walk.stop();
    let read = timing::phase("snapshot.read");
    let digests = digest_members(root, &rels, PARALLEL_READ_FLOOR)?;
    read.stop();
    let asker = caller::asker();
    asker.check()?;
    let fold = timing::phase("snapshot.fold");
    // Keyed and ordered exactly as `domain_snapshot_with_leaves` keys and
    // orders its own leaves — a `BTreeMap` over the raw name bytes is the
    // same sequence `leaves.iter().map(|(rel, d)| (hash_name(rel), *d))`
    // produces there, because `hash_name` is order-preserving on the paths
    // `hash_domain` returns.
    let mut leaves: BTreeMap<PathBuf, [u8; 32]> = BTreeMap::new();
    for (i, (rel, digest)) in rels.iter().zip(digests).enumerate() {
        if i.is_multiple_of(64) {
            asker.check()?;
        }
        leaves.insert(rel.clone(), digest);
    }
    let leaf_refs: Vec<(&[u8], [u8; 32])> =
        leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
    let folded = try_served_root(&leaf_refs, domain.version())?;
    fold.stop();
    whole.stop();
    Ok(folded)
}

/// One member's bytes + leaf digest, refusal-shaped exactly as the serial
/// loop always was: a member that cannot be read refuses the whole snapshot,
/// naming the member (`CorpusMemberError`) — the raw OS error carries no path.
fn read_and_digest_member(root: &WorkspaceRoot, rel: &Path) -> io::Result<(Vec<u8>, [u8; 32])> {
    let bytes = read_regular_nonblock(&root.0.join(rel)).map_err(|e| {
        corpus_member_refusal(
            e.kind(),
            &display_name(hash_name(rel)),
            format!("cannot be read ({e})"),
        )
    })?;
    let digest = model::leaf_digest(&bytes);
    Ok((bytes, digest))
}

/// The snapshot's read+digest sweep, parallel above `floor` — the byte half
/// of the git-class pass (§ A.7 measurement companion; the stat half landed
/// with [`DomainCache::walk_tree`] / [`member_identities`], this is the same
/// discipline applied where the bytes are).
///
/// Order-preserving contiguous chunks on 2–8 scoped workers, merged in spawn
/// order — so the returned rows AND the first refusal match the serial loop
/// exactly: chunks are ordered slices, each chunk stops at its own first
/// refusal, and the merge takes the earliest chunk's. A worker panic resumes
/// on the caller (the [`member_identities`] posture).
fn read_and_digest_members(
    root: &WorkspaceRoot,
    rels: &[PathBuf],
    floor: usize,
) -> io::Result<Vec<(Vec<u8>, [u8; 32])>> {
    sweep_members(rels, floor, |rel| read_and_digest_member(root, rel))
}

/// The one member sweep behind [`read_and_digest_members`], [`digest_members`]
/// and [`domain_snapshot_kept`]: `each` over `rels`, in order.
fn sweep_members<T: Send>(
    rels: &[PathBuf],
    floor: usize,
    each: impl Fn(&Path) -> io::Result<T> + Sync,
) -> io::Result<Vec<T>> {
    let asker = &caller::asker();
    let each = |rel: &PathBuf| {
        asker.check()?;
        each(rel)
    };
    if rels.is_empty() || rels.len() < floor {
        return rels.iter().map(each).collect();
    }
    // Clamped LOWER than the stat sweep's (2, 8): reads move bytes through
    // the kernel's per-file open/read path, which CONTENDS under wide
    // fan-out — measured on the 24k/146MB corpus, an 8-way `cat` sweep is
    // SLOWER than serial (0.77s vs 0.52s wall, 7x the system CPU) while
    // 3-way is the knee (0.29s). Four threads keep digest work overlapped
    // with reads without tipping into that contention.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let chunk = rels.len().div_ceil(workers);
    let each = &each;
    std::thread::scope(|scope| {
        let handles: Vec<_> = rels
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || chunk.iter().map(each).collect::<io::Result<Vec<_>>>())
            })
            .collect();
        let mut rows = Vec::with_capacity(rels.len());
        for handle in handles {
            match handle.join() {
                Ok(chunk_rows) => rows.extend(chunk_rows?),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        Ok(rows)
    })
}

/// [`domain_snapshot`] over a DIFFERENT INTERVAL: the worktree snapshot with an
/// overlay of the bytes another interval carries, folded by the same domain
/// filter and the same fold.
///
/// [`domain_snapshot`] reads the worktree, while a pre-commit fence is asked
/// about the index: staging a forged file and restoring the worktree leaves a
/// snapshot that describes bytes no commit will record. The overlay is how a
/// caller holding the other interval's bytes folds them through the one fold.
///
/// `overlay` is `(workspace-relative path, content)`: `Some(bytes)` replaces or
/// adds a file, `None` removes one. Entries outside the hash domain are ignored
/// here — they are not hashed in either interval — so a caller may pass whatever
/// its producer reported without filtering it first.
///
/// Names stay the exact strings the inputs carry (merkle-spec §4/§9: a `&str`
/// name folds as its UTF-8 bytes — identity, never a rewrite). The map key is
/// a [`PathBuf`] for ORDER only — component-wise, the order [`walk`] and
/// [`hash_domain`] emit — so the returned list is order-identical to
/// [`domain_snapshot`]'s over the same tree; the emitted NAME is the input
/// string verbatim, carried beside the key, never re-derived from it. Both
/// inputs are UTF-8-named by type, so this fold covers the SERVABLE
/// interval — the same set [`domain_snapshot`] returns.
#[must_use]
pub fn overlay_snapshot(
    worktree: &DomainFiles,
    overlay: &[(String, Option<Vec<u8>>)],
    domain: &domain::Domain,
) -> (DomainFiles, model::MerkleRoot) {
    let mut keyed: BTreeMap<PathBuf, (String, Vec<u8>)> = worktree
        .iter()
        .map(|(rel, bytes)| (PathBuf::from(rel), (rel.clone(), bytes.clone())))
        .collect();
    for (rel, content) in overlay {
        let path = PathBuf::from(rel);
        if !domain.contains(&path) {
            continue;
        }
        match content {
            Some(bytes) => {
                keyed.insert(path, (rel.clone(), bytes.clone()));
            }
            None => {
                keyed.remove(&path);
            }
        }
    }
    let files: DomainFiles = keyed.into_values().collect();
    let leaf_refs: Vec<(&[u8], [u8; 32])> = files
        .iter()
        .map(|(p, b)| (p.as_bytes(), model::leaf_digest(b)))
        .collect();
    let folded = served_root(&leaf_refs, domain.version());
    (files, folded)
}

/// The raw name bytes a workspace-relative path contributes to a merkle fold
/// (merkle-spec §4/§9 name truthfulness): the `OsStr` bytes verbatim — `/` as
/// segment separator, every other byte a name byte. Never a decode, never a
/// separator rewrite. The ONE conversion point from walk output to fold input,
/// so no hash path can re-grow a lossy spelling.
#[must_use]
pub fn hash_name(rel: &Path) -> &[u8] {
    rel.as_os_str().as_bytes()
}

/// Display spelling for a member name in refusal prose (merkle-spec §9 display
/// law): a valid-UTF-8 name verbatim (identity — two-way, zero loss); a name
/// with no UTF-8 spelling escaped injectively — `\` doubled, each invalid byte
/// as `\xNN` — so a refusal can never name the wrong member. Takes the raw
/// name bytes ([`hash_name`]'s output).
#[must_use]
pub fn display_name(name: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(name) {
        return s.to_owned();
    }
    let mut bytes = name;
    let mut out = String::with_capacity(bytes.len() + 8);
    let push_valid = |out: &mut String, s: &str| {
        for c in s.chars() {
            if c == '\\' {
                out.push_str("\\\\");
            } else {
                out.push(c);
            }
        }
    };
    loop {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                push_valid(&mut out, s);
                return out;
            }
            Err(e) => {
                let (valid, rest) = bytes.split_at(e.valid_up_to());
                // `valid` is valid UTF-8 by `valid_up_to`'s contract.
                push_valid(&mut out, std::str::from_utf8(valid).unwrap_or(""));
                let bad = e.error_len().unwrap_or(rest.len());
                for b in &rest[..bad] {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\x{b:02X}"); // infallible on String
                }
                bytes = &rest[bad..];
            }
        }
    }
}

/// The typed corpus-scoped refusal: the corpus cannot be served because ONE
/// member fails a condition. A corpus-scoped condition reported without its
/// locus makes every file look individually corrupt — the caller pins the
/// refusal on whatever file they asked for and has nothing to fix. Scope,
/// member, and condition ride together so every face can name the poison file.
/// Carried inside an [`io::Error`] whose kind is the mint's choice (the raw
/// OS kind for a read failure), so existing kind splits keep working; faces
/// that want the locus structurally use [`corpus_member_error`].
#[derive(Debug)]
pub struct CorpusMemberError {
    /// The mint's `io::ErrorKind` — the one discriminator, so the churn
    /// teaching below and the wire's `corpus_race` mapping read the same
    /// fact rather than two.
    pub kind: io::ErrorKind,
    /// The workspace-relative path of the offending member.
    pub member: String,
    /// What the member fails, human-stated (`is not UTF-8 (…)`).
    pub condition: String,
}

impl CorpusMemberError {
    /// The reason alone, without the recovery line. A face that carries the
    /// recovery class STRUCTURALLY — the wire frame's own `recovery` field —
    /// uses this; a text face uses [`Display`](std::fmt::Display), which
    /// teaches the class in words because it has nowhere else to put it.
    #[must_use]
    pub fn reason(&self) -> String {
        format!(
            "the corpus cannot be served: {} {}",
            self.member, self.condition
        )
    }
}

impl std::fmt::Display for CorpusMemberError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason())?;
        // A member that is simply GONE is ordinary corpus churn — an
        // unrelated writer moved or deleted a file the caller never named,
        // and the next read derives from the corpus as it is now. Only that
        // family gets the line: a permission fault or a poison member
        // persists, and promising a re-issue would be false. Class per §8's
        // `corpus_race` binding (retry), the same one the wire seam mints.
        if self.kind == io::ErrorKind::NotFound {
            write!(
                f,
                "\n  → the member left the corpus while it was being read, and \
                 nothing you named is wrong — re-issue the call (recovery: retry)"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CorpusMemberError {}

/// Mint the LISTING refusal for the directory at `rel_dir` — the traversal's
/// counterpart to [`corpus_member_refusal`], so a walk that cannot enumerate
/// names WHERE it failed instead of an errno alone. `condition` states what
/// failed (`cannot be listed`); the OS error rides inside it. The workspace
/// root spells itself `.`, since its workspace-relative path is empty and a
/// refusal must never name nothing.
///
/// Minted at the LEAF throw and carried up: this mint is reached only from a
/// raw `std::fs` failure, and every frame above the throw propagates with `?`,
/// so the locus the deepest frame wrote survives the return. A wrap applied on
/// the way up would rename the innermost failing directory after each of its
/// ancestors in turn — the deepest frame is the only one that knows which
/// directory refused, so it mints and every frame above it carries.
///
/// `kind` is preserved through [`corpus_member_refusal`], so the
/// `e.kind() == NotFound` splits that steer control flow across this crate
/// keep reading the same fact.
fn corpus_listing_refusal(e: &io::Error, rel_dir: &Path, condition: &str) -> io::Error {
    let locus = display_name(hash_name(rel_dir));
    let locus = if locus.is_empty() { "." } else { &locus };
    corpus_member_refusal(e.kind(), locus, format!("{condition} ({e})"))
}

/// `read_dir` with the walk's locus already attached — the ONE door every
/// corpus traversal opens a directory through, so an unreadable directory
/// names itself at the throw rather than reaching a face as a bare errno.
/// `rel_dir` is the directory's workspace-relative path (empty at the root).
fn list_dir(abs_dir: &Path, rel_dir: &Path) -> io::Result<fs::ReadDir> {
    fs::read_dir(abs_dir).map_err(|e| corpus_listing_refusal(&e, rel_dir, "cannot be listed"))
}

/// Mint the corpus-member refusal for `member` — the ONE constructor, so the
/// [`corpus_member_error`] split cannot drift from the mint.
fn corpus_member_refusal(kind: io::ErrorKind, member: &str, condition: String) -> io::Error {
    io::Error::new(
        kind,
        CorpusMemberError {
            kind,
            member: member.to_string(),
            condition,
        },
    )
}

/// The offending corpus member inside an I/O error, when the error is a
/// corpus-scoped refusal ([`CorpusMemberError`]).
#[must_use]
pub fn corpus_member_error(e: &io::Error) -> Option<&CorpusMemberError> {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<CorpusMemberError>())
}

/// Parse a [`domain_snapshot`] into the corpus name index + document map — the
/// EXPENSIVE half of a resident rebuild, and the only parser. `files` is
/// consumed (the bytes become the documents' `raw`).
///
/// **Degradation is per-file** (node-rev-merkle-spec §3, "Files that are not
/// valid UTF-8"): a non-UTF-8 member is never lossy-decoded (§8 row 1 — the
/// same refusal [`load`] makes) and never parsed — it serves no spans/nodes —
/// but it does not poison the corpus. Its bytes already participated in the
/// root ([`domain_snapshot`] folds raw bytes), so integrity coverage and span
/// service stay independent properties. The skipped members come back in the
/// third slot as member → condition, so a face asked for one directly can
/// mint the per-file `invalid_utf8` naming it.
#[must_use]
pub fn build_corpus(
    files: DomainFiles,
) -> (model::CorpusIndex, model::Docs, BTreeMap<String, String>) {
    let building = timing::phase("corpus.build");
    let mut docs = model::Docs::new();
    let mut unserved = BTreeMap::new();
    for (rel, parsed) in parse_members(files) {
        match parsed {
            Ok(doc) => {
                docs.insert(rel, Arc::new(doc));
            }
            Err(condition) => {
                unserved.insert(rel, condition);
            }
        }
    }
    let out = (corpus_index_of(&docs), docs, unserved);
    building.stop();
    out
}

/// Members below this count parse on the caller's thread — thread spawn only
/// where the corpus is wide enough to pay for it (the [`PARALLEL_READ_FLOOR`]
/// posture, same value).
const PARALLEL_PARSE_FLOOR: usize = 64;

/// Parse every member, in input order — CHUNKED ACROSS WORKER THREADS above
/// [`PARALLEL_PARSE_FLOOR`], because this is the whole-corpus rebuild's
/// serial half: on a large root the one-member-at-a-time loop was the single
/// largest CPU phase of a daemon cold start, paid while every read refuses
/// `corpus_warming`.
///
/// Order-preserving contiguous chunks, merged in spawn order, so the returned
/// rows match the serial loop exactly; the maps built from them cannot tell
/// the difference (`corpus_build_parallel.rs` holds that law). Clamped at 8
/// like the stat sweep, not the read's 4: parse is pure CPU on bytes already
/// in memory — there is no kernel open/read path to contend on. A worker
/// panic resumes on the caller (the [`member_identities`] posture).
fn parse_members(files: DomainFiles) -> Vec<(String, Result<model::Document, String>)> {
    if files.len() < PARALLEL_PARSE_FLOOR {
        return files.into_iter().map(parse_member).collect();
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    let chunk = files.len().div_ceil(workers);
    let mut chunks: Vec<DomainFiles> = Vec::with_capacity(workers);
    let mut rest = files;
    while rest.len() > chunk {
        let tail = rest.split_off(chunk);
        chunks.push(rest);
        rest = tail;
    }
    chunks.push(rest);
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || chunk.into_iter().map(parse_member).collect::<Vec<_>>())
            })
            .collect();
        let mut rows = Vec::with_capacity(handles.len().saturating_mul(chunk));
        for handle in handles {
            match handle.join() {
                Ok(chunk_rows) => rows.extend(chunk_rows),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        rows
    })
}

/// One member's parse — the loop body [`build_corpus`] always had, factored
/// so the serial and chunked paths cannot drift.
fn parse_member((rel, bytes): (String, Vec<u8>)) -> (String, Result<model::Document, String>) {
    match String::from_utf8(bytes) {
        Ok(text) => {
            // Parse borrowing, then MOVE the text into the document. The
            // obvious spelling — `model::build(text.clone(), parse(&text))`
            // — copies every member's whole text, because Rust evaluates
            // the clone before the borrow that made it look necessary. On
            // the 37 800-member / 212 MiB root that is a second copy of the
            // entire corpus, allocated and dropped, inside `corpus.build`.
            let nodes = syntax::parse(&text);
            (rel, Ok(model::build(text, nodes)))
        }
        Err(e) => (rel, Err(format!("is not UTF-8 ({})", e.utf8_error()))),
    }
}

/// The corpus name index over `docs`, in the docs map's own (path) order —
/// the ONE index constructor, shared by [`build_corpus`] and
/// [`update_corpus`] so the two build paths cannot disagree on multi-candidate
/// order.
fn corpus_index_of(docs: &model::Docs) -> model::CorpusIndex {
    let mut index = model::CorpusIndex::new();
    for (rel, doc) in docs {
        index.insert(rel, doc);
    }
    index
}

/// One incremental corpus pass's product ([`update_corpus`]): the same parts a
/// from-scratch [`build_corpus`] yields, plus the leaf set and fold they were
/// built at, plus how many documents this pass actually parsed and indexed.
#[derive(Debug)]
pub struct CorpusUpdate<S = model::Docs> {
    /// The name index over the FINAL docs map — equal to a from-scratch
    /// build's. The prior build's own allocation when no mover touched it.
    pub index: Arc<model::CorpusIndex>,
    /// The updated documents, keyed by workspace-relative path.
    pub docs: S,
    /// The updated unserved map (non-UTF-8 CONTENT members).
    pub unserved: BTreeMap<String, String>,
    /// The leaf set the fold describes — the next pass's delta baseline.
    pub leaves: model::Leaves,
    /// The fold of `leaves` — what the engine is stamped with.
    pub root: model::MerkleRoot,
    /// Documents parsed by THIS pass (movers only) — the [`build_corpus`]
    /// zero-parse proof, kept per-pass.
    pub parsed: usize,
    /// Documents THIS pass entered into the name index: the movers that
    /// added, re-aliased or restored a document against a prior index, or
    /// every document when the prior carried none.
    pub indexed: usize,
    /// UTF-8 workspace-relative paths this pass touched (added, changed,
    /// removed, or restored from a prior hole). Every path outside `touched`
    /// kept its exact prior membership and `NodeRev`.
    pub touched: Vec<String>,
}

/// One mover between a prior build's leaf set and the current one
/// ([`leaf_delta`]): `Some(digest)` — present now, added or changed, with the
/// digest the current set records; `None` — gone.
pub type LeafMove = (PathBuf, Option<[u8; 32]>);

/// The movers between `prior` and `fresh`: every member whose digest moved,
/// that `fresh` added, or that `fresh` lacks — by ONE ordered merge of the
/// two sets (merkle-spec §6.8). Both sides iterate in `PathBuf` order, so
/// equal members meet in lockstep: no per-member search, and only movers
/// allocate. `fresh` must iterate in `PathBuf` order.
pub fn leaf_delta<'a>(
    prior: &model::Leaves,
    fresh: impl IntoIterator<Item = (&'a PathBuf, [u8; 32])>,
) -> Vec<LeafMove> {
    let mut moves = Vec::new();
    let mut old = prior.iter().peekable();
    for (rel, digest) in fresh {
        // Equal spellings first — the lockstep case, one memcmp — and the
        // component order only where the two sides differ.
        let mut order = std::cmp::Ordering::Less;
        while let Some((was, prior_digest)) = old.peek() {
            order = if was.as_os_str() == rel.as_os_str() {
                std::cmp::Ordering::Equal
            } else {
                (*was).cmp(rel)
            };
            match order {
                std::cmp::Ordering::Less => {
                    moves.push(((*was).clone(), None));
                    old.next();
                }
                std::cmp::Ordering::Equal => {
                    if **prior_digest != digest {
                        moves.push((rel.clone(), Some(digest)));
                    }
                    old.next();
                    break;
                }
                std::cmp::Ordering::Greater => break,
            }
        }
        if order != std::cmp::Ordering::Equal {
            moves.push((rel.clone(), Some(digest)));
        }
    }
    moves.extend(old.map(|(was, _)| (was.clone(), None)));
    moves
}

/// The documents an incremental pass ([`update_corpus_with`]) starts from
/// and produces: one slot per served member, keyed by workspace-relative
/// path. A clone shares the ordered tree and the slots it carries
/// across generations (merkle-spec §6.8). [`model::Docs`] is the
/// eager map; a residency generation keeps sheddable slots instead.
pub trait SlotMap: Clone {
    /// One member's slot.
    type Slot;
    /// Members held.
    fn len(&self) -> usize;
    /// Whether no member is held.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The slot held at `rel`.
    fn get(&self, rel: &str) -> Option<&Self::Slot>;
    /// Whether `rel` is held.
    fn contains_key(&self, rel: &str) -> bool {
        self.get(rel).is_some()
    }
    /// Take `rel`'s slot out.
    fn remove(&mut self, rel: &str) -> Option<Self::Slot>;
    /// Hold `slot` at `rel`, in place of the slot held there.
    fn insert(&mut self, rel: String, slot: Self::Slot);
    /// The aliases `slot`'s document was entered into the name index under
    /// ([`model::doc_aliases`]).
    fn indexed_aliases(slot: &Self::Slot) -> Vec<String>;
    /// Borrowed view of [`Self::indexed_aliases`] when the slot keeps them as
    /// a contiguous slice, avoiding per-document allocation during bulk cold
    /// index builds.
    fn indexed_aliases_slice(_slot: &Self::Slot) -> Option<&[String]> {
        None
    }
    /// The name index over every held member, for a prior that carries none.
    ///
    /// # Errors
    /// A map that cannot produce it without loading documents.
    fn index(&self) -> io::Result<model::CorpusIndex>;
}

impl SlotMap for model::Docs {
    type Slot = Arc<model::Document>;
    fn len(&self) -> usize {
        Self::len(self)
    }
    fn get(&self, rel: &str) -> Option<&Self::Slot> {
        Self::get(self, rel)
    }
    fn remove(&mut self, rel: &str) -> Option<Self::Slot> {
        Self::remove(self, rel)
    }
    fn insert(&mut self, rel: String, slot: Self::Slot) {
        Self::insert(self, rel, slot);
    }
    fn indexed_aliases(slot: &Self::Slot) -> Vec<String> {
        model::doc_aliases(slot)
    }
    fn index(&self) -> io::Result<model::CorpusIndex> {
        Ok(corpus_index_of(self))
    }
}

/// The build an incremental pass ([`update_corpus`]) updates: its parts, its
/// recorded leaf set, and its name index when it has one.
///
/// The parts must describe every UTF-8-named leaf in exactly one of `docs`
/// and `unserved` — every builder inserts a member's leaf together with its
/// document or condition. A prior whose counts disagree pays one scan for
/// its holes, which the pass re-reads as movers.
#[derive(Debug)]
pub struct CorpusPrior<'a, S = model::Docs> {
    /// The prior documents, keyed by workspace-relative path.
    pub docs: &'a S,
    /// The prior unserved map.
    pub unserved: &'a BTreeMap<String, String>,
    /// The leaf set the prior was built at.
    pub leaves: &'a model::Leaves,
    /// The prior name index — a resident engine's. `None` (the §6.9 restored
    /// prior) builds the index from the final docs.
    pub index: Option<&'a Arc<model::CorpusIndex>>,
}

// A prior is four shared references, whatever its slot map: copying it
// copies none of them.
impl<S> Clone for CorpusPrior<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for CorpusPrior<'_, S> {}

/// Members of `prior.leaves` its parts do not describe: a UTF-8-named leaf
/// with neither a document nor a condition. Reached only when the counts
/// disagree — non-UTF-8 names, or a prior that broke the builder invariant.
fn prior_holes<S: SlotMap>(prior: &CorpusPrior<'_, S>) -> Vec<LeafMove> {
    prior
        .leaves
        .iter()
        .filter(|(rel, _)| {
            rel.to_str().is_some_and(|rel| {
                !prior.docs.contains_key(rel) && !prior.unserved.contains_key(rel)
            })
        })
        .map(|(rel, digest)| (rel.clone(), Some(*digest)))
        .collect()
}

/// Rebuild a corpus INCREMENTALLY against a prior build, at the cost of the
/// change (merkle-spec §6.8). `moves` are the movers between the prior's
/// leaf set and the current §12.2 one — [`leaf_delta`], or
/// [`DomainCache::leaf_delta`] — never the whole current set.
///
/// The pass starts from the prior's maps, so an unmoved member keeps its
/// parsed document by shared reference (pointer clone, never a document
/// copy) — or its unserved condition — bytes untouched, and costs no
/// search. A mover present now is read NOW, its digest re-derived from the
/// very bytes parsed, so the per-member stamp==bytes atomicity of
/// [`domain_snapshot`] is preserved for everything this pass parses. A gone
/// mover drops. A mover that vanishes between the leaf pass and the read
/// drops the same way (the fold describes what was actually built); any other
/// read failure refuses the pass whole — the Law A-3c posture, unchanged.
///
/// The name index is the prior's own allocation while no mover changes its
/// rows; a mover that does is patched to the position a from-scratch build
/// gives it ([`model::CorpusIndex::insert_ordered`]). A prior with no index
/// builds one over the final docs.
///
/// The returned root folds the resulting leaf set. `fresh_root` is the
/// served root the caller's memo minted for exactly the set `moves`
/// describes (taken with them under one lock): when every mover read the
/// digest it was planned with, the built set equals that one, the fold of
/// equal inputs is that same value by §4.2.1 purity, and no tree is rebuilt
/// (§6.8's fold-free rebuild stamp). A divergent set — a mover vanished or
/// changed between snapshot and read — or `None` folds fresh through
/// [`served_root`], byte-identical to what [`domain_snapshot`] folds over
/// the same tree state.
///
/// [`PARALLEL_UPDATE_FLOOR`] or more movers are loaded in parallel
/// ([`load_movers`]) and applied in mover order, so the product and the
/// refusal are the one-at-a-time pass's.
///
/// # Errors
/// I/O failure loading the domain config or reading a moved member.
pub fn update_corpus(
    root: &WorkspaceRoot,
    prior: &CorpusPrior<'_>,
    moves: &[LeafMove],
    fresh_root: Option<&model::MerkleRoot>,
) -> io::Result<CorpusUpdate> {
    update_corpus_at(
        root,
        prior,
        moves,
        fresh_root,
        PARALLEL_UPDATE_FLOOR,
        |_, doc| Ok(Arc::new(doc)),
    )
}

enum PublishedBody<Slot> {
    Absent,
    Slot(Slot),
    Unserved(String),
}

struct PublishedMover<Slot> {
    digest: Option<[u8; 32]>,
    diverged: bool,
    body: PublishedBody<Slot>,
}

fn load_and_publish_parallel<Slot, F>(
    root: &WorkspaceRoot,
    work: &[&LeafMove],
    publish: F,
) -> io::Result<Vec<PublishedMover<Slot>>>
where
    Slot: Send,
    F: Fn(&str, model::Document, [u8; 32]) -> io::Result<Slot> + Sync,
{
    struct AbortOnDrop<'a> {
        armed: bool,
        failed: &'a AtomicBool,
    }
    impl Drop for AbortOnDrop<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.failed.store(true, Ordering::Release);
            }
        }
    }

    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get().clamp(2, 8))
        .min(work.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let asker = caller::asker();

    let mut rows: Vec<(usize, io::Result<PublishedMover<Slot>>)> = std::thread::scope(|scope| {
        let mut spawner_guard = AbortOnDrop {
            armed: true,
            failed: &failed,
        };
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let next = &next;
                let failed = &failed;
                let asker = &asker;
                let publish = &publish;
                scope.spawn(move || {
                    let mut worker_guard = AbortOnDrop {
                        armed: true,
                        failed,
                    };
                    let mut local = Vec::new();
                    while !failed.load(Ordering::Acquire) {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(entry) = work.get(at) else {
                            break;
                        };
                        if let Err(gone) = asker.check() {
                            failed.store(true, Ordering::Release);
                            local.push((at, Err(gone)));
                            break;
                        }
                        let res = load_mover(root, entry).and_then(|loaded| {
                            let body = match loaded.body {
                                MoverBody::Absent => PublishedBody::Absent,
                                MoverBody::Unserved(why) => PublishedBody::Unserved(why),
                                MoverBody::Doc(doc) => {
                                    let rel_str = entry.0.to_str().ok_or_else(|| {
                                        io::Error::other("non-UTF-8 mover produced a document")
                                    })?;
                                    let digest = loaded.digest.ok_or_else(|| {
                                        io::Error::other("parsed mover missing digest")
                                    })?;
                                    // Publish slot and drop `doc` immediately on this worker.
                                    let slot = publish(rel_str, doc, digest)?;
                                    PublishedBody::Slot(slot)
                                }
                            };
                            Ok(PublishedMover {
                                digest: loaded.digest,
                                diverged: loaded.diverged,
                                body,
                            })
                        });
                        if res.is_err() {
                            failed.store(true, Ordering::Release);
                        }
                        local.push((at, res));
                    }
                    worker_guard.armed = false;
                    local
                })
            })
            .collect();
        spawner_guard.armed = false;
        let mut all = Vec::with_capacity(work.len());
        for handle in handles {
            match handle.join() {
                Ok(local) => all.extend(local),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        all
    });
    rows.sort_unstable_by_key(|(at, _)| *at);
    let mut published = Vec::with_capacity(rows.len());
    for (_, res) in rows {
        published.push(res?);
    }
    Ok(published)
}

type AssembledCorpus<S> = (
    S,
    BTreeMap<String, String>,
    model::Leaves,
    Arc<model::CorpusIndex>,
    usize,
    usize,
    bool,
);

fn assemble_cold_parallel<S>(
    work: Vec<&LeafMove>,
    published: Vec<PublishedMover<S::Slot>>,
) -> AssembledCorpus<S>
where
    S: SlotMap + FromIterator<(String, S::Slot)>,
{
    let mut slot_rows: Vec<(String, S::Slot)> = Vec::with_capacity(published.len());
    let mut leaf_rows: Vec<(PathBuf, [u8; 32])> = Vec::with_capacity(published.len());
    let mut unserved = BTreeMap::new();
    let mut parsed = 0usize;
    let mut diverged = false;
    for ((rel, _), item) in work.into_iter().zip(published) {
        diverged |= item.diverged;
        if let Some(digest) = item.digest {
            leaf_rows.push((rel.clone(), digest));
        }
        let Some(rel_str) = rel.to_str() else {
            continue;
        };
        match item.body {
            PublishedBody::Absent => {}
            PublishedBody::Slot(slot) => {
                parsed += 1;
                slot_rows.push((rel_str.to_owned(), slot));
            }
            PublishedBody::Unserved(why) => {
                unserved.insert(rel_str.to_owned(), why);
            }
        }
    }
    // `work` is sorted by `PathBuf` (component order), which can differ from
    // `String` byte order across directories (e.g. `a/b.md` vs `a-b.md`); sort
    // `slot_rows` by `String` so `GenerationMap::from_iter` always hits its
    // linear bottom-up `pack` fast path.
    slot_rows.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let indexed = slot_rows.len();
    let owned_aliases: Vec<Vec<String>>;
    let index = if slot_rows
        .first()
        .is_some_and(|(_, s)| S::indexed_aliases_slice(s).is_some())
    {
        model::CorpusIndex::from_sorted_aliases(
            slot_rows
                .iter()
                .map(|(p, s)| (p.as_str(), S::indexed_aliases_slice(s).unwrap_or(&[]))),
        )
    } else {
        owned_aliases = slot_rows
            .iter()
            .map(|(_, s)| S::indexed_aliases(s))
            .collect();
        model::CorpusIndex::from_sorted_aliases(
            slot_rows
                .iter()
                .zip(&owned_aliases)
                .map(|((p, _), aliases)| (p.as_str(), aliases.as_slice())),
        )
    };
    let docs: S = slot_rows.into_iter().collect();
    let leaves: model::Leaves = leaf_rows.into_iter().collect();
    (
        docs,
        unserved,
        leaves,
        Arc::new(index),
        parsed,
        indexed,
        diverged,
    )
}

fn apply_incremental_parallel<S: SlotMap>(
    prior: &CorpusPrior<'_, S>,
    work: Vec<&LeafMove>,
    published: Vec<PublishedMover<S::Slot>>,
) -> io::Result<AssembledCorpus<S>> {
    let mut docs = prior.docs.clone();
    let mut unserved = prior.unserved.clone();
    let mut leaves = prior.leaves.clone();
    let mut index = prior.index.cloned();
    let mut parsed = 0usize;
    let mut indexed = 0usize;
    let mut diverged = false;
    for ((rel, _), item) in work.into_iter().zip(published) {
        let rel_str = rel.to_str();
        let was = rel_str
            .and_then(|rel| docs.get(rel))
            .map(S::indexed_aliases);
        if let Some(rel) = rel_str {
            unserved.remove(rel);
        }
        diverged |= item.diverged;
        if let Some(digest) = item.digest {
            leaves.insert(rel.clone(), digest);
        } else {
            leaves.remove(rel);
        }
        let Some(rel_str) = rel_str else {
            continue;
        };
        match item.body {
            PublishedBody::Absent => {
                if let Some(index) = index.as_mut()
                    && let Some(was) = was.as_deref()
                {
                    Arc::make_mut(index).remove_aliases(rel_str, was);
                }
                docs.remove(rel_str);
            }
            PublishedBody::Unserved(condition) => {
                if let Some(index) = index.as_mut()
                    && let Some(was) = was.as_deref()
                {
                    Arc::make_mut(index).remove_aliases(rel_str, was);
                }
                unserved.insert(rel_str.to_owned(), condition);
                docs.remove(rel_str);
            }
            PublishedBody::Slot(slot) => {
                parsed += 1;
                if let Some(index) = index.as_mut() {
                    let now_aliases = S::indexed_aliases(&slot);
                    indexed +=
                        patch_index_aliases(index, rel_str, was.as_deref(), Some(now_aliases));
                }
                docs.insert(rel_str.to_owned(), slot);
            }
        }
    }
    let index = if let Some(index) = index {
        index
    } else {
        indexed = docs.len();
        Arc::new(docs.index()?)
    };
    Ok((docs, unserved, leaves, index, parsed, indexed, diverged))
}

/// Parallel bounded-memory form of [`update_corpus_with`] (merkle-spec §6.8):
/// when `moves` (plus any prior holes) reaches `PARALLEL_UPDATE_FLOOR`, a
/// bounded worker pool (`2..=8` threads) loads each mover, calls `publish`
/// on that worker thread with the parsed document and its verified leaf
/// digest, and drops the document tree before claiming the next mover.
/// At most one parsed document tree per worker is live at once, avoiding an
/// eager corpus allocation while utilizing the host's cores.
///
/// Preserves deterministic lowest-index error semantics: on any read,
/// cancellation or `publish` failure, workers stop claiming new indices and
/// the refusal of the lowest failing index in `work` order is returned.
///
/// # Errors
/// As [`update_corpus_with`].
pub fn update_corpus_with_parallel<S, F>(
    root: &WorkspaceRoot,
    prior: &CorpusPrior<'_, S>,
    moves: &[LeafMove],
    fresh_root: Option<&model::MerkleRoot>,
    publish: F,
) -> io::Result<CorpusUpdate<S>>
where
    S: SlotMap + FromIterator<(String, S::Slot)>,
    S::Slot: Send + Sync,
    F: Fn(&str, model::Document, [u8; 32]) -> io::Result<S::Slot> + Sync,
{
    let domain = domain::Domain::load(root)?;
    let holes = if prior.docs.len() + prior.unserved.len() == prior.leaves.len() {
        Vec::new()
    } else {
        let planned: std::collections::BTreeSet<&PathBuf> =
            moves.iter().map(|(rel, _)| rel).collect();
        let mut holes = prior_holes(prior);
        holes.retain(|(rel, _)| !planned.contains(rel));
        holes
    };
    let work: Vec<&LeafMove> = moves.iter().chain(&holes).collect();
    if work.len() < PARALLEL_UPDATE_FLOOR {
        return update_corpus_at(root, prior, moves, fresh_root, usize::MAX, |rel, doc| {
            let digest = model::leaf_digest(doc.raw.as_bytes());
            publish(rel, doc, digest)
        });
    }

    let published = load_and_publish_parallel(root, &work, publish)?;
    let touched: Vec<String> = work
        .iter()
        .filter_map(|(rel, _)| rel.to_str().map(str::to_owned))
        .collect();
    let prior_empty = prior.docs.is_empty() && prior.unserved.is_empty() && prior.leaves.is_empty();
    let strictly_sorted = work.windows(2).all(|w| w[0].0 < w[1].0);

    let (docs, unserved, leaves, index, parsed, indexed, diverged) =
        if prior_empty && strictly_sorted {
            assemble_cold_parallel(work, published)
        } else {
            apply_incremental_parallel(prior, work, published)?
        };

    let folded = match fresh_root {
        Some(root) if !diverged => root.clone(),
        _ => {
            let leaf_refs: Vec<(&[u8], [u8; 32])> =
                leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
            served_root(&leaf_refs, domain.version())
        }
    };
    Ok(CorpusUpdate {
        index,
        docs,
        unserved,
        leaves,
        root: folded,
        parsed,
        indexed,
        touched,
    })
}

/// [`patch_index`] driven directly from a slot's recorded aliases so an
/// incremental parallel pass never re-borrows the dropped document.
fn patch_index_aliases(
    index: &mut Arc<model::CorpusIndex>,
    rel: &str,
    was: Option<&[String]>,
    now: Option<Vec<String>>,
) -> usize {
    match (was, now) {
        (Some(was), Some(now)) => {
            if was == now.as_slice() {
                return 0;
            }
            Arc::make_mut(index).replace_aliases(rel, was, now);
            1
        }
        (None, Some(now)) => {
            Arc::make_mut(index).insert_ordered_aliases(rel, &now);
            1
        }
        (Some(was), None) => {
            Arc::make_mut(index).remove_aliases(rel, was);
            0
        }
        (None, None) => 0,
    }
}

/// [`update_corpus`] over any [`SlotMap`]: each parsed mover is entered into
/// the name index, then handed to `publish`, whose slot the pass holds in its
/// place. The rows of a replaced or removed member are removed by the
/// aliases its prior slot was indexed under, so no prior document is read.
///
/// Movers load one at a time: each is published before the next is read, so
/// a `publish` that sheds the document holds one mover's tree at a time
/// (merkle-spec §6.8).
///
/// # Errors
/// I/O failure loading the domain config or reading a moved member, a
/// `publish` failure, or a prior with no name index whose map cannot build
/// one ([`SlotMap::index`]). Any of them refuses the pass whole.
pub fn update_corpus_with<S: SlotMap>(
    root: &WorkspaceRoot,
    prior: &CorpusPrior<'_, S>,
    moves: &[LeafMove],
    fresh_root: Option<&model::MerkleRoot>,
    publish: impl FnMut(&str, model::Document) -> io::Result<S::Slot>,
) -> io::Result<CorpusUpdate<S>> {
    update_corpus_at(root, prior, moves, fresh_root, usize::MAX, publish)
}

/// The incremental pass behind [`update_corpus`] and [`update_corpus_with`].
/// `parallel_floor` or more movers are all loaded first, in parallel
/// ([`load_movers`]), then applied in mover order; fewer are loaded and
/// applied one at a time ([`load_mover`]). Both arms apply the same loaded
/// movers in the same order, so for a `publish` that cannot fail and has no
/// effect of its own ([`update_corpus`]'s) the floor decides only when a
/// mover is read, never what the pass returns.
///
/// The parallel arm calls `publish` only after every mover has loaded. With a
/// `publish` that can fail, or that acts on each mover, the arms differ: when
/// one mover's `publish` fails and a later mover cannot be read, the
/// one-at-a-time arm returns the `publish` failure and the parallel arm
/// returns the read refusal, having published nothing. A caller with such a
/// `publish` passes `usize::MAX` ([`update_corpus_with`]).
fn update_corpus_at<S: SlotMap>(
    root: &WorkspaceRoot,
    prior: &CorpusPrior<'_, S>,
    moves: &[LeafMove],
    fresh_root: Option<&model::MerkleRoot>,
    parallel_floor: usize,
    mut publish: impl FnMut(&str, model::Document) -> io::Result<S::Slot>,
) -> io::Result<CorpusUpdate<S>> {
    let domain = domain::Domain::load(root)?;
    let holes = if prior.docs.len() + prior.unserved.len() == prior.leaves.len() {
        Vec::new()
    } else {
        let planned: std::collections::BTreeSet<&PathBuf> =
            moves.iter().map(|(rel, _)| rel).collect();
        let mut holes = prior_holes(prior);
        holes.retain(|(rel, _)| !planned.contains(rel));
        holes
    };
    // Start from the prior's maps: an unmoved member is already in place,
    // its document by shared reference (merkle-spec §6.8). Only movers are
    // touched below.
    let mut docs = prior.docs.clone();
    let mut unserved = prior.unserved.clone();
    let mut leaves = prior.leaves.clone();
    let mut index = prior.index.cloned();
    let mut parsed = 0usize;
    let mut indexed = 0usize;
    // The built set equals the planned one unless a mover's bytes moved
    // again (or vanished) between the leaf pass and this read.
    let mut diverged = false;
    let work: Vec<&LeafMove> = moves.iter().chain(&holes).collect();
    let touched: Vec<String> = work
        .iter()
        .filter_map(|(rel, _)| rel.to_str().map(str::to_owned))
        .collect();
    let mut apply = |rel: &PathBuf, mover: LoadedMover| -> io::Result<()> {
        let rel_str = rel.to_str();
        let was = rel_str
            .and_then(|rel| docs.get(rel))
            .map(S::indexed_aliases);
        if let Some(rel) = rel_str {
            unserved.remove(rel);
        }
        diverged |= mover.diverged;
        if let Some(digest) = mover.digest {
            leaves.insert(rel.clone(), digest);
        } else {
            leaves.remove(rel);
        }
        // Non-UTF-8 NAME: integrity-covered, never servable — the leaf
        // alone is the whole member.
        let Some(rel_str) = rel_str else {
            return Ok(());
        };
        let doc = match mover.body {
            MoverBody::Absent => None,
            MoverBody::Doc(doc) => {
                parsed += 1;
                Some(doc)
            }
            MoverBody::Unserved(condition) => {
                unserved.insert(rel_str.to_owned(), condition);
                None
            }
        };
        if let Some(index) = index.as_mut() {
            indexed += patch_index(index, rel_str, was.as_deref(), doc.as_ref());
        }
        if let Some(doc) = doc {
            let slot = publish(rel_str, doc)?;
            docs.insert(rel_str.to_owned(), slot);
        } else {
            docs.remove(rel_str);
        }
        Ok(())
    };
    if work.len() >= parallel_floor {
        let loaded = load_movers(root, &work)?;
        for ((rel, _), mover) in work.into_iter().zip(loaded) {
            apply(rel, mover)?;
        }
    } else {
        for mover in work {
            apply(&mover.0, load_mover(root, mover)?)?;
        }
    }
    let index = if let Some(index) = index {
        index
    } else {
        indexed = docs.len();
        Arc::new(docs.index()?)
    };
    // §6.8 fold-free rebuild stamp: the pass still folds its OWN leaf set —
    // when that set is byte-equal to the snapshot it planned against, the
    // fold of equal inputs IS the snapshot's minted root (§4.2.1 purity),
    // so no tree is rebuilt. Divergence (or no snapshot root) pays the flat
    // build over what was actually built — the honest rare price.
    let folded = match fresh_root {
        Some(root) if !diverged => root.clone(),
        _ => {
            let leaf_refs: Vec<(&[u8], [u8; 32])> =
                leaves.iter().map(|(rel, d)| (hash_name(rel), *d)).collect();
            served_root(&leaf_refs, domain.version())
        }
    };
    Ok(CorpusUpdate {
        index,
        docs,
        unserved,
        leaves,
        root: folded,
        parsed,
        indexed,
        touched,
    })
}

/// Movers at or above this count are loaded in parallel by [`update_corpus`].
const PARALLEL_UPDATE_FLOOR: usize = 16;

/// One mover as [`load_mover`] found it on disk, before the pass's maps see
/// it.
struct LoadedMover {
    /// The digest of the bytes read — the leaf the pass records. `None` for
    /// a mover that is gone.
    digest: Option<[u8; 32]>,
    /// The mover left the planned set: the bytes read are not the planned
    /// ones, or it vanished between the leaf pass and this read.
    diverged: bool,
    body: MoverBody,
}

/// What a loaded mover gives the corpus.
enum MoverBody {
    /// Nothing to serve: gone, or a non-UTF-8 name (its leaf alone is the
    /// whole member).
    Absent,
    /// The document parsed from the bytes the digest was taken over.
    Doc(model::Document),
    /// Non-UTF-8 content: the unserved condition.
    Unserved(String),
}

/// Load one mover: read it now, re-derive its digest from the very bytes
/// read, and parse those bytes. Touches the disk and nothing else, so movers
/// load in any order and on any thread.
fn load_mover(root: &WorkspaceRoot, (rel, want): &LeafMove) -> io::Result<LoadedMover> {
    let Some(want) = want else {
        return Ok(LoadedMover {
            digest: None,
            diverged: false,
            body: MoverBody::Absent,
        });
    };
    let bytes = match read_regular_nonblock(&root.0.join(rel)) {
        Ok(bytes) => bytes,
        // Vanished since the leaf pass: not part of what this pass
        // builds, exactly as a fresh walk would report it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(LoadedMover {
                digest: None,
                diverged: true,
                body: MoverBody::Absent,
            });
        }
        Err(e) => {
            return Err(corpus_member_refusal(
                e.kind(),
                &display_name(hash_name(rel)),
                format!("cannot be read ({e})"),
            ));
        }
    };
    let digest = model::leaf_digest(&bytes);
    let body = if rel.to_str().is_none() {
        MoverBody::Absent
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => {
                // Parse borrowing, then MOVE the text in (`parse_member`).
                let nodes = syntax::parse(&text);
                MoverBody::Doc(model::build(text, nodes))
            }
            Err(e) => MoverBody::Unserved(format!("is not UTF-8 ({})", e.utf8_error())),
        }
    };
    Ok(LoadedMover {
        digest: Some(digest),
        diverged: digest != *want,
        body,
    })
}

/// [`load_mover`] over every mover of `work`, on scoped workers, returned in
/// `work` order — or the refusal of the FIRST mover in `work` order that
/// fails, the one a one-at-a-time loop stops at.
///
/// Workers claim movers one index at a time from a shared cursor, so one
/// large member never holds a fixed share of the list behind it. Once a mover
/// fails no further index is claimed: indexes are claimed in order, so every
/// mover before the failed one is already claimed and is loaded to its end,
/// which makes the lowest failed index among the loaded rows the first
/// failure of the whole list. A worker panic resumes on the caller (the
/// [`member_identities`] posture).
fn load_movers(root: &WorkspaceRoot, work: &[&LeafMove]) -> io::Result<Vec<LoadedMover>> {
    // Each worker reads files, so the width is the read sweep's
    // ([`read_and_digest_members`], where the measurement is recorded), not
    // the parse sweep's.
    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get().clamp(2, 4))
        .min(work.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let mut rows: Vec<(usize, io::Result<LoadedMover>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut rows = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(mover) = work.get(at) else {
                            break;
                        };
                        let loaded = load_mover(root, mover);
                        if loaded.is_err() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        rows.push((at, loaded));
                    }
                    rows
                })
            })
            .collect();
        let mut rows = Vec::with_capacity(work.len());
        for handle in handles {
            match handle.join() {
                Ok(worker_rows) => rows.extend(worker_rows),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        rows
    });
    rows.sort_unstable_by_key(|(at, _)| *at);
    rows.into_iter().map(|(_, loaded)| loaded).collect()
}

/// Move one member's rows in a prior build's name index from its prior
/// version — present when `was` names the aliases that version was indexed
/// under — to its document `now`; either may be absent. The index allocation
/// stays shared when the member's rows do not change (same document set and
/// same aliases): a content edit costs the index nothing. Returns `1` when
/// `now` entered the index.
fn patch_index(
    index: &mut Arc<model::CorpusIndex>,
    rel: &str,
    was: Option<&[String]>,
    now: Option<&model::Document>,
) -> usize {
    match (was, now) {
        (Some(was), Some(now)) => {
            let aliases = model::doc_aliases(now);
            if was == aliases {
                return 0;
            }
            Arc::make_mut(index).replace_aliases(rel, was, aliases);
            1
        }
        (None, Some(now)) => {
            Arc::make_mut(index).insert_ordered(rel, now);
            1
        }
        (Some(was), None) => {
            Arc::make_mut(index).remove_aliases(rel, was);
            0
        }
        (None, None) => 0,
    }
}

/// A process-unique suffix source for staging paths (combined with the pid and
/// a nanosecond stamp) so concurrent or retried commits never collide on a temp
/// file name.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The typed write-conflict marker: the splice target's live disk bytes no
/// longer equal the validated pre-image — an out-of-band writer landed
/// between validate and commit. Carried inside an [`io::Error`] (via
/// [`write_conflict`]); callers split it from ordinary I/O failure with
/// [`is_write_conflict`] and map it to their typed refusal.
#[derive(Debug)]
pub struct WriteConflict {
    /// The workspace-relative (or staged destination) path that drifted.
    pub path: PathBuf,
    /// What a set commit undid before it refused ([`StagedSet::commit`]);
    /// `None` when nothing had landed.
    undone: Option<String>,
}

impl std::fmt::Display for WriteConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "write conflict: {} changed on disk between validate and commit — \
             refusing to splice validated spans into drifted bytes; re-read and retry",
            self.path.display()
        )?;
        match &self.undone {
            Some(undone) => write!(f, ". {undone}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for WriteConflict {}

/// Mint the write-conflict [`io::Error`] for `path` — the constructor every
/// door uses (a set that had begun adds what it undid, [`rollback_error`]), so
/// the [`is_write_conflict`] split cannot drift from the mint.
#[must_use]
pub fn write_conflict(path: &Path) -> io::Error {
    io::Error::other(WriteConflict {
        path: path.to_path_buf(),
        undone: None,
    })
}

/// The cross-process WRITE lock: an exclusive advisory `flock(2)` on
/// `.meridian/write.lock`, held by the wire write choke-point across its
/// whole critical section (pre-batch read → validate → verify → renames), so
/// two cooperating meridian writers — resident registry daemon, `mrd` — can
/// never interleave read→rename (the lost-update window
/// the in-memory CAS guards cannot see). `LOCK_NB` acquire: a held lock is
/// [`io::ErrorKind::WouldBlock`], surfaced by the caller as the fast typed
/// `workspace_busy` refusal — it never waits, so a hung holder can never make
/// callers hang. Released on drop — by an EXPLICIT unlock, not by the fd
/// close (see [`WriteLock`]'s Drop).
///
/// Stated residuals: out-of-band writers (editors, git, bash) do not take this
/// lock — they are covered by detection (the pre-rename verify →
/// `write_conflict`), not prevention. The run plane serializes on its own
/// `.meridian/run.lock`; run applies and wire splices do not serialize
/// against each other — EXCEPT the daemon-side delta-mint bracket
/// (§ A.8 run-delta ruling): a run apply with an armed frame sink holds
/// THIS lock across its commit and ring advance, so the detector cannot
/// classify a governed run commit as external change.
///
/// `flock` locks belong to the open file description, so two independent
/// acquires contend even within one process — in-process concurrent writers
/// refuse `workspace_busy` exactly like cross-process ones.
#[derive(Debug)]
pub struct WriteLock {
    // Held open for its fd; released by the explicit `flock(LOCK_UN)` in Drop.
    file: File,
    /// The workspace this lock was acquired on. The write door takes its
    /// workspace identity from the lock, so a lock and a root cannot be
    /// paired wrongly.
    root: WorkspaceRoot,
    /// The `flock.hold.<holder>` span ([`Self::timed`]), reported at release.
    hold: Option<timing::Phase>,
}

/// The write-flock holder observed when [`WriteLock::acquire_within`] returned
/// [`io::ErrorKind::WouldBlock`] on the current thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyLockHolder {
    /// Held by another thread inside this daemon process (`door`, `detect`,
    /// `backstop`, `prime`, `handover`, `run`) for `held` so far.
    InProcess {
        holder: &'static str,
        held: std::time::Duration,
    },
    /// Held by another process (no entry in `WRITE_LOCK_HOLDERS` at the
    /// instant `flock(LOCK_NB)` returned `WouldBlock`).
    External,
}

thread_local! {
    static LAST_BUSY_LOCK_HOLDER: std::cell::Cell<Option<BusyLockHolder>> =
        const { std::cell::Cell::new(None) };
}

/// The write flock's holders inside this process, by workspace root: the name
/// each took in [`WriteLock::timed`] and when it took it. A refused acquire
/// reads it to say who kept it out ([`WriteLock::holder`]).
static WRITE_LOCK_HOLDERS: std::sync::Mutex<BTreeMap<PathBuf, (&'static str, std::time::Instant)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Release the lock explicitly, before the fd closes: a `flock` lock belongs to
/// the open file description, and a concurrent `fork` in any other thread holds
/// a copy of this fd until its exec (`FD_CLOEXEC` acts at exec, not at fork).
/// Closing our fd in that window would leave the lock held by the child's copy,
/// so every other writer refuses `workspace_busy` for a critical section that
/// already finished. `LOCK_UN` acts on the description itself.
impl Drop for WriteLock {
    fn drop(&mut self) {
        // The holder's name leaves before the unlock: once the lock is free
        // the next holder may name itself, and this drop must not erase it.
        if self.hold.is_some() {
            WRITE_LOCK_HOLDERS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.root.0);
        }
        // SAFETY: flock on a valid open fd we own; the fd outlives the call.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        if let Some(hold) = self.hold.take() {
            hold.stop();
        }
    }
}

impl WriteLock {
    /// Try to acquire the exclusive write lock, creating `.meridian/` and the
    /// lockfile on first use. Never blocks: a held lock returns
    /// [`io::ErrorKind::WouldBlock`] immediately.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when another writer holds the lock; any
    /// other I/O failure creating or locking the lockfile (the caller maps it
    /// to a typed engine error, never unwraps).
    pub fn acquire(root: &WorkspaceRoot) -> io::Result<Self> {
        Self::acquire_within(root, std::time::Duration::ZERO)
    }

    /// [`acquire`](Self::acquire), retried every `LOCK_POLL` until `budget`
    /// has passed — [`lock_within`]'s shape for the flock. For the one caller
    /// that must observe under the flock rather than skip (a subscribe's
    /// priming); every other caller keeps the non-blocking try.
    ///
    /// Creates `.meridian` single-level only (never `create_dir_all`), so
    /// acquiring against a moved or deleted workspace root returns
    /// [`io::ErrorKind::NotFound`] and never resurrects the missing root as a
    /// ghost directory.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when the lock stayed held for the whole
    /// `budget`; [`io::ErrorKind::NotFound`] when the workspace root does not
    /// exist; any other failure [`acquire`](Self::acquire) names, at once.
    pub fn acquire_within(root: &WorkspaceRoot, budget: std::time::Duration) -> io::Result<Self> {
        let dir = root.0.join(".meridian");
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(&dir) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => return Err(err),
                    Err(meta_err) => return Err(meta_err),
                }
            }
            Err(err) => return Err(err),
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("write.lock"))?;
        let deadline = std::time::Instant::now() + budget;
        loop {
            // SAFETY: flock on a valid open fd; the fd outlives the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                LAST_BUSY_LOCK_HOLDER.with(|slot| slot.set(None));
                return Ok(Self {
                    file,
                    root: root.clone(),
                    hold: None,
                });
            }
            let e = io::Error::last_os_error();
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if e.kind() != io::ErrorKind::WouldBlock || left.is_zero() {
                if e.kind() == io::ErrorKind::WouldBlock {
                    let snapshot = match Self::holder(root) {
                        Some((holder, held)) => BusyLockHolder::InProcess { holder, held },
                        None => BusyLockHolder::External,
                    };
                    LAST_BUSY_LOCK_HOLDER.with(|slot| slot.set(Some(snapshot)));
                }
                return Err(e);
            }
            std::thread::sleep(LOCK_POLL.min(left));
        }
    }

    /// Clear any thread-local busy-lock snapshot left by an earlier op on this thread.
    pub fn clear_last_busy_holder() {
        LAST_BUSY_LOCK_HOLDER.with(|slot| slot.set(None));
    }

    /// Read the thread-local busy-lock snapshot captured on the latest `WouldBlock`
    /// without clearing it.
    #[must_use]
    pub fn peek_last_busy_holder() -> Option<BusyLockHolder> {
        LAST_BUSY_LOCK_HOLDER.with(std::cell::Cell::get)
    }

    /// Consume the thread-local busy-lock snapshot captured on the latest `WouldBlock`
    /// on this thread.
    #[must_use]
    pub fn take_last_busy_holder() -> Option<BusyLockHolder> {
        LAST_BUSY_LOCK_HOLDER.with(std::cell::Cell::take)
    }

    /// Time this hold under `name` (a `flock.hold.<holder>` phase,
    /// `run-plane.md` § Timing phases): one line at release, covering the
    /// hold from this call — made right after the acquire that won — to the
    /// unlock. The wait before the acquire is the holder's own and not in it.
    /// The name is also what a writer refused during this hold is told
    /// ([`Self::holder`]).
    #[must_use]
    pub fn timed(mut self, name: &'static str) -> Self {
        WRITE_LOCK_HOLDERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.root.0.clone(), (name, std::time::Instant::now()));
        self.hold = Some(timing::phase(name));
        self
    }

    /// Who holds `root`'s write flock inside this process and for how long so
    /// far: the name its holder took in [`Self::timed`], without the
    /// `flock.hold.` prefix (`door`, `detect`, `backstop`, `prime`,
    /// `handover`, `run`). `None` when no holder in this process named
    /// itself: the lock is free, or another process holds it.
    #[must_use]
    pub fn holder(root: &WorkspaceRoot) -> Option<(&'static str, std::time::Duration)> {
        WRITE_LOCK_HOLDERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&root.0)
            .map(|(name, since)| {
                (
                    name.strip_prefix("flock.hold.").unwrap_or(name),
                    since.elapsed(),
                )
            })
    }

    /// All workspace roots currently recorded as holding a timed write flock
    /// inside this process ([`Self::timed`]). Used by daemon shutdown
    /// (`end_commits`) so in-flight commits on workspaces whose ring was
    /// evicted or unregistered are waited out alongside `ring_workspaces()`.
    #[must_use]
    pub fn held_workspaces() -> Vec<PathBuf> {
        WRITE_LOCK_HOLDERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// The workspace this lock is held on. A door that needs both a lock and
    /// the workspace being written takes the workspace from HERE instead of
    /// accepting it as a second parameter — two values that must agree become
    /// one value that cannot disagree.
    #[must_use]
    pub fn root(&self) -> &WorkspaceRoot {
        &self.root
    }
}

/// The file that moved, when `e` is a [`write_conflict`]: its absolute
/// destination.
#[must_use]
pub fn write_conflict_path(e: &io::Error) -> Option<&Path> {
    let conflict = e.get_ref()?.downcast_ref::<WriteConflict>()?;
    Some(&conflict.path)
}

/// Is this I/O error the typed write-conflict refusal ([`write_conflict`])?
#[must_use]
pub fn is_write_conflict(e: &io::Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.downcast_ref::<WriteConflict>().is_some())
}

/// Execute a validated batch as a two-file atomic commit (contract §6.5, §6.1).
///
/// The batch is the sealed [`model::ValidatedBatch`] — the ONLY entry to disk.
/// Its fields are private, so only `model`'s CAS validation mints one,
/// so an unvalidated write is unconstructable at this call site. `content_path`
/// receives the content edits (`batch.edits()`); when `batch.receipt()` is `Some`,
/// `receipt_path` MUST also be `Some` and names the (distinct) receipt file
/// that receives the append. Paths are threaded separately because the seal is
/// deliberately path-less.
///
/// # The validated pre-image
/// `expected_content` is the content file's EXACT bytes the caller validated
/// the batch against (the bytes whose offsets `batch.edits()` spans index). The
/// splice SOURCE is these bytes — this function never re-reads the file to
/// splice into, so validated spans can never land in drifted bytes. Before the
/// renames commit anything, the live destination is compared against this
/// pre-image (and the receipt file against its stage-time read): a mismatch
/// refuses with the typed [`write_conflict`] error and no file is touched. The
/// residual window (verify → rename) is stated. Under the ruled B authority
/// (construction step 6) the write flock is not on the publish path: this
/// pre-image compare is what refuses a second in-process writer inside the
/// one authority, so the content+receipt pairing cannot become silent loss
/// (`docs/laws.md` Amendment — the one state owner). Out-of-band writers
/// (editors, git, bash) remain a detectable lost update, never a torn file.
/// The live write door still holds the interim flock until the cutover; the
/// verify is what stays load-bearing either way.
///
/// # Commit discipline — the atomic-write law (§6.5 + §14)
/// Every byte reaches disk via **tmp + fsync + rename**; no in-place write
/// path exists. Both temp files are fully written and fsync'd FIRST, then the
/// content file is renamed (committing it), then the receipt file — each
/// rename made durable by an fsync of its parent directory.
///
/// # Crash window — a STATED limit (§6.5)
/// A crash BETWEEN the two renames lands content-without-receipt: the content
/// commit is durable, the receipt's is not yet. Because each file is replaced
/// by an atomic rename, no file is ever torn — recovery is re-derive (a cold
/// rebuild yields the correct root of whatever landed) and the orphaned
/// intent is exactly what a receipt lint finds.
///
/// # Seam contract (enforced fail-loud)
/// `receipt_path` presence MUST match `batch.receipt()` presence, and
/// `receipt_path` MUST differ from `content_path` — a same-file receipt would
/// let the second rename clobber the first (§6.5 "two files"). Both
/// violations return [`io::ErrorKind::InvalidInput`] before any byte is
/// written. The receipt append must be an empty span (an EOF append) — a
/// replacing receipt span is the same `InvalidInput` refusal.
///
/// # The candidate
/// `candidate` is the sealed [`model::CandidateDocument`] the caller gated —
/// only `model` mints one, so a door that lands bytes without building a
/// candidate does not compile. This primitive's bytes are computed (batch
/// applied to pre-image) rather than supplied, so the tie is checked: a
/// candidate whose bytes differ from the splice result is `InvalidInput`
/// before any temp is written.
///
/// # Errors
/// The seam-contract violations above (`InvalidInput`), a candidate that is not
/// the splice result (`InvalidInput`), the typed [`write_conflict`] refusal
/// (live bytes ≠ validated pre-image — nothing landed), or any I/O failure at a
/// tmp-write, fsync, or rename step.
pub fn apply_batch(
    root: &WorkspaceRoot,
    content_path: &Path,
    receipt_path: Option<&Path>,
    batch: &model::ValidatedBatch,
    expected_content: &[u8],
    candidate: &model::CandidateDocument,
) -> io::Result<()> {
    stage_batch(
        root,
        content_path,
        receipt_path,
        batch,
        expected_content,
        candidate,
    )?
    .commit()
}

/// Birth one file: write the sealed `candidate`'s bytes to `rel_path`
/// atomically (tmp+fsync+rename, the crate's one write discipline — never in
/// place), refusing if the destination is already occupied (the `if_absent`
/// CAS at file grain). Parent directories are created first — a birth may
/// name a fresh subtree.
///
/// # The candidate
/// The bytes ARE [`model::CandidateDocument::raw`], so the document the caller
/// gated and the bytes that land are the same object by construction.
///
/// # `if_absent` is enforced in the kernel
/// The occupancy check (`symlink_metadata`, so a symlink or a dangling link
/// counts as occupied) runs BEFORE staging so an already-occupied path stages
/// nothing, and the landing rename uses [`rename_new`]
/// (`renameat2(RENAME_NOREPLACE)` / `renamex_np(RENAME_EXCL)`) so a file
/// created between the check and the rename is never overwritten. On a
/// filesystem without an exclusive rename, [`rename_new`] falls back to a
/// stat immediately before a plain rename.
///
/// # Errors
/// [`io::ErrorKind::AlreadyExists`] when the destination is occupied (the
/// `if_absent` violation); any I/O failure at mkdir, tmp-write, fsync, or
/// rename.
pub fn create_file(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<()> {
    create_file_defer_dir_sync(root, rel_path, candidate)?.flush();
    Ok(())
}

/// [`create_file`], deferring the parent directory's best-effort `fsync(2)`
/// into [`PendingDirSyncs`] so a write door can flush it after releasing the
/// shared memo hold while still holding `.meridian/write.lock`.
///
/// # Errors
/// As [`create_file`].
pub fn create_file_defer_dir_sync(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<PendingDirSyncs> {
    let dst = root.0.join(rel_path);
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "create refused: the path is already occupied (if_absent)",
        ));
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let staged = stage_file(&dst, candidate.raw().as_bytes())?;
    if let Err(e) = rename_new_only(&staged) {
        let _ = fs::remove_file(&staged.tmp);
        return Err(e);
    }
    let mut syncs = PendingDirSyncs::default();
    syncs.push_parent(&staged.dst);
    Ok(syncs)
}

/// Death of one file: remove `rel_path`, then best-effort fsync its parent
/// directory so the deletion survives a crash (`docs/laws.md` § Amendment —
/// the fsync class). The rev-CAS (remove-what-you-read) is the CALLER's — it
/// compares the read rev against the live file before calling; this only
/// executes the death.
///
/// # Errors
/// [`io::ErrorKind::NotFound`] when the path is already gone; any other I/O
/// failure at unlink.
pub fn remove_file(root: &WorkspaceRoot, rel_path: &Path) -> io::Result<()> {
    remove_file_defer_dir_sync(root, rel_path)?.flush();
    Ok(())
}

/// [`remove_file`], deferring the parent directory's best-effort `fsync(2)`
/// into [`PendingDirSyncs`] so a write door can flush it after releasing the
/// shared memo hold while still holding `.meridian/write.lock`.
///
/// # Errors
/// As [`remove_file`].
pub fn remove_file_defer_dir_sync(
    root: &WorkspaceRoot,
    rel_path: &Path,
) -> io::Result<PendingDirSyncs> {
    let dst = root.0.join(rel_path);
    caller::landed();
    fs::remove_file(&dst)?;
    let mut syncs = PendingDirSyncs::default();
    syncs.push_parent(&dst);
    Ok(syncs)
}

/// Overwrite one existing file's whole bytes with the sealed `candidate`'s,
/// atomically (tmp+fsync+rename beside the destination — the crate's one
/// write discipline, never in place). Unlike [`create_file`] this carries NO
/// `if_absent` guard: the caller has already CAS-guarded the file's read rev,
/// so the overwrite is the committed edge of a checked write. The
/// destination's parent must exist (a whole-file overwrite never mints a
/// fresh subtree); a missing file is the caller's CAS-drift concern, surfaced
/// here as the rename's own I/O error, never silently created.
///
/// As with [`create_file`], the bytes ARE [`model::CandidateDocument::raw`] —
/// gated document and landed bytes are one object by construction.
///
/// # Errors
/// Any I/O failure at tmp-write, fsync, or rename.
pub fn replace_file(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<()> {
    replace_file_defer_dir_sync(root, rel_path, candidate)?.flush();
    Ok(())
}

/// [`replace_file`], deferring the parent directory's best-effort `fsync(2)`
/// into [`PendingDirSyncs`] so a write door can flush it after releasing the
/// shared memo hold while still holding `.meridian/write.lock`.
///
/// # Errors
/// As [`replace_file`].
pub fn replace_file_defer_dir_sync(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<PendingDirSyncs> {
    let dst = root.0.join(rel_path);
    let staged = stage_file(&dst, candidate.raw().as_bytes())?;
    if let Err(e) = rename_only(&staged) {
        let _ = fs::remove_file(&staged.tmp);
        return Err(e);
    }
    let mut syncs = PendingDirSyncs::default();
    syncs.push_parent(&staged.dst);
    Ok(syncs)
}

/// One existing file staged to a fsync'd temp beside its destination, awaiting
/// pre-image verification and atomic rename under the commit lock. Dropping
/// without calling [`Self::commit`] removes the staged temp file.
pub struct StagedReplace {
    file: Option<StagedFile>,
    expected: Vec<u8>,
    new_bytes: Vec<u8>,
}

/// Stage an existing file's replacement bytes to a fsync'd temp outside the
/// tree lock. No destination is touched until [`StagedReplace::commit`] runs.
///
/// # Errors
/// Any I/O failure at tmp-write or fsync.
pub fn stage_replace(
    root: &WorkspaceRoot,
    rel_path: &Path,
    expected: &[u8],
    candidate: &model::CandidateDocument,
) -> io::Result<StagedReplace> {
    stage_replace_bytes(root, rel_path, expected, candidate.raw().as_bytes())
}

/// [`stage_replace`] for a reference carrier that is not a corpus member (a
/// `.canvas`): there is no [`model::CandidateDocument`] to seal and no
/// stored-form guard to run — the caller owns what the bytes mean. It is
/// deliberately not a general "write any bytes" door: a markdown page written
/// through here would bypass the guards every markdown write path exists to
/// run.
///
/// # Errors
/// Any I/O failure at tmp-write or fsync.
pub fn stage_replace_bytes(
    root: &WorkspaceRoot,
    rel_path: &Path,
    expected: &[u8],
    bytes: &[u8],
) -> io::Result<StagedReplace> {
    let staged = stage_file(&root.0.join(rel_path), bytes)?;
    Ok(StagedReplace {
        file: Some(staged),
        expected: expected.to_vec(),
        new_bytes: bytes.to_vec(),
    })
}

/// Stage an existing file's replacement bytes into `staging_dir` when
/// `staging_dir` shares a filesystem with the destination's parent (falling
/// back beside the destination across mount boundaries). Keeping staged temps
/// in one directory under `.meridian/` prevents a concurrent rename of a
/// referring directory from carrying a temp file away and lets a later run
/// sweep leftovers of a dead process.
///
/// # Errors
/// [`io::ErrorKind::NotFound`] when the destination's parent directory no
/// longer exists; any I/O failure at tmp-write or fsync.
pub fn stage_replace_in(
    root: &WorkspaceRoot,
    staging_dir: &Path,
    rel_path: &Path,
    expected: &[u8],
    candidate: &model::CandidateDocument,
) -> io::Result<StagedReplace> {
    stage_replace_bytes_in(
        root,
        staging_dir,
        rel_path,
        expected,
        candidate.raw().as_bytes(),
    )
}

/// [`stage_replace_in`] for a reference carrier that is not a corpus member (a
/// `.canvas`).
///
/// # Errors
/// As [`stage_replace_in`].
pub fn stage_replace_bytes_in(
    root: &WorkspaceRoot,
    staging_dir: &Path,
    rel_path: &Path,
    expected: &[u8],
    bytes: &[u8],
) -> io::Result<StagedReplace> {
    let dst = root.0.join(rel_path);
    let dst_dir = dst.parent().unwrap_or_else(|| Path::new("."));
    let dst_meta = fs::metadata(dst_dir)?;
    let tmp = if same_filesystem(&dst_meta, staging_dir) {
        temp_path_in(staging_dir, &dst)
    } else {
        temp_path_for(&dst)
    };
    if let Err(e) = write_fsync(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(StagedReplace {
        file: Some(StagedFile { tmp, dst }),
        expected: expected.to_vec(),
        new_bytes: bytes.to_vec(),
    })
}

/// Remove leftover `.<name>.<pid>.<nanos>.<seq>.tmp` files in `staging_dir`
/// whose owning process is no longer alive. Best-effort; ignores missing
/// directories and live processes.
pub fn sweep_dead_staged_temps(staging_dir: &Path) {
    let Ok(entries) = fs::read_dir(staging_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pid) = staged_temp_pid(name) else {
            continue;
        };
        if !pid_alive(pid) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn staged_temp_pid(name: &str) -> Option<u32> {
    let stem = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let mut parts = stem.rsplitn(4, '.');
    let _seq: u64 = parts.next()?.parse().ok()?;
    let _nanos: u128 = parts.next()?.parse().ok()?;
    let pid: u32 = parts.next()?.parse().ok()?;
    let _base = parts.next()?;
    (pid > 0).then_some(pid)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: `kill(pid, 0)` sends no signal; it only checks process existence.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
fn same_filesystem(dst_dir_meta: &fs::Metadata, staging_dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    fs::metadata(staging_dir).is_ok_and(|m| m.dev() == dst_dir_meta.dev())
}

#[cfg(not(unix))]
fn same_filesystem(_dst_dir_meta: &fs::Metadata, _staging_dir: &Path) -> bool {
    false
}

fn temp_path_in(dir: &Path, dst: &Path) -> PathBuf {
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{pid}.{nanos}.{seq}.tmp"))
}

impl StagedReplace {
    /// Verify the live destination still holds the pre-image loaded before the
    /// commit lock, then atomically rename and best-effort fsync the parent
    /// directory.
    ///
    /// # Errors
    /// [`write_conflict`] when the destination moved or vanished; any I/O
    /// failure reading the destination or renaming.
    pub fn commit(self) -> io::Result<()> {
        self.commit_defer_dir_sync()?.flush();
        Ok(())
    }

    /// [`Self::commit`], deferring the parent directory's best-effort
    /// `fsync(2)` into [`PendingDirSyncs`] so a write door can flush it after
    /// releasing the shared memo hold while still holding `.meridian/write.lock`.
    ///
    /// # Errors
    /// As [`Self::commit`].
    pub fn commit_defer_dir_sync(mut self) -> io::Result<PendingDirSyncs> {
        let Some(staged) = self.file.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged replace already consumed",
            ));
        };
        let live = match read_regular_nonblock(&staged.dst) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&staged.tmp);
                return Err(write_conflict(&staged.dst));
            }
            Err(e) => {
                let _ = fs::remove_file(&staged.tmp);
                return Err(e);
            }
        };
        if live != self.expected {
            let _ = fs::remove_file(&staged.tmp);
            return Err(write_conflict(&staged.dst));
        }
        if let Err(e) = rename_only(&staged) {
            let _ = fs::remove_file(&staged.tmp);
            return Err(e);
        }
        let mut syncs = PendingDirSyncs::default();
        syncs.push_parent(&staged.dst);
        Ok(syncs)
    }

    /// Verify the live destination still holds the pre-image loaded before the
    /// commit lock, then atomically rename without fsyncing the parent
    /// directory. Returns the destination's parent directory so a multi-file
    /// caller can deduplicate parent directory fsyncs across a batch.
    ///
    /// # Errors
    /// [`write_conflict`] when the destination moved or vanished; any I/O
    /// failure reading the destination or renaming.
    pub fn commit_unsynced(mut self) -> io::Result<PathBuf> {
        let Some(staged) = self.file.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged replace already consumed",
            ));
        };
        let live = match read_regular_nonblock(&staged.dst) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&staged.tmp);
                return Err(write_conflict(&staged.dst));
            }
            Err(e) => {
                let _ = fs::remove_file(&staged.tmp);
                return Err(e);
            }
        };
        if live != self.expected {
            let _ = fs::remove_file(&staged.tmp);
            return Err(write_conflict(&staged.dst));
        }
        caller::landed();
        if let Err(e) = fs::rename(&staged.tmp, &staged.dst) {
            let _ = fs::remove_file(&staged.tmp);
            return Err(e);
        }
        Ok(staged
            .dst
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf))
    }

    /// Convert this staged replacement into a single-file [`StagedCommit`] so
    /// it can attach a receipt and commit atomically with other staged members.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] if this replace was already consumed.
    pub fn into_commit(mut self) -> io::Result<StagedCommit> {
        let Some(content) = self.file.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged replace already consumed",
            ));
        };
        Ok(StagedCommit {
            content,
            content_new: std::mem::take(&mut self.new_bytes),
            content_expected: std::mem::take(&mut self.expected),
            receipt: None,
            receipt_expected: None,
        })
    }
}

impl Drop for StagedReplace {
    fn drop(&mut self) {
        if let Some(staged) = self.file.take() {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

/// One newborn file staged to a fsync'd temp beside its destination, awaiting
/// `if_absent` verification and atomic rename under the commit lock. Dropping
/// without calling [`Self::commit`] removes the staged temp file.
pub struct StagedCreate {
    file: Option<StagedFile>,
    new_bytes: Vec<u8>,
}

/// Stage a newborn file to a fsync'd temp outside the tree lock when its parent
/// directory already exists (never creating parent directories before the
/// commit lock is held). Returns `Ok(None)` when the parent directory does not
/// exist yet so the caller falls back to [`create_file`] under the commit lock.
///
/// # Errors
/// Any I/O failure at tmp-write or fsync.
pub fn stage_create_if_parent_exists(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<Option<StagedCreate>> {
    let dst = root.0.join(rel_path);
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Ok(None);
    }
    stage_create(root, rel_path, candidate).map(Some)
}

/// Stage a newborn file, making its parent directories: the commit lock's
/// half of [`stage_create_if_parent_exists`], for a birth into a fresh
/// subtree.
///
/// # Errors
/// Any I/O failure at mkdir, tmp-write or fsync.
pub fn stage_create(
    root: &WorkspaceRoot,
    rel_path: &Path,
    candidate: &model::CandidateDocument,
) -> io::Result<StagedCreate> {
    let dst = root.0.join(rel_path);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let staged = stage_file(&dst, candidate.raw().as_bytes())?;
    Ok(StagedCreate {
        file: Some(staged),
        new_bytes: candidate.raw().as_bytes().to_vec(),
    })
}

impl StagedCreate {
    /// Verify the destination is still absent (`if_absent`), then atomically
    /// rename via [`rename_new`] and best-effort fsync the parent directory.
    ///
    /// # Errors
    /// [`io::ErrorKind::AlreadyExists`] when the destination is occupied; any
    /// I/O failure at rename.
    pub fn commit(self) -> io::Result<()> {
        self.commit_defer_dir_sync()?.flush();
        Ok(())
    }

    /// [`Self::commit`], deferring the parent directory's best-effort
    /// `fsync(2)` into [`PendingDirSyncs`] so a write door can flush it after
    /// releasing the shared memo hold while still holding `.meridian/write.lock`.
    ///
    /// # Errors
    /// As [`Self::commit`].
    pub fn commit_defer_dir_sync(mut self) -> io::Result<PendingDirSyncs> {
        let Some(staged) = self.file.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged create already consumed",
            ));
        };
        if fs::symlink_metadata(&staged.dst).is_ok() {
            let _ = fs::remove_file(&staged.tmp);
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "create refused: the path is already occupied (if_absent)",
            ));
        }
        if let Err(e) = rename_new_only(&staged) {
            let _ = fs::remove_file(&staged.tmp);
            return Err(e);
        }
        let mut syncs = PendingDirSyncs::default();
        syncs.push_parent(&staged.dst);
        Ok(syncs)
    }
}

impl Drop for StagedCreate {
    fn drop(&mut self) {
        if let Some(staged) = self.file.take() {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

/// Overwrite one existing file's whole bytes, atomically — the same
/// tmp+fsync+rename discipline [`replace_file`] takes, for bytes with no
/// document to gate and no pre-image to compare: a write door putting back,
/// under its own lock, what it had replaced. It is deliberately not a general
/// "write any bytes" door: a markdown page written through here would bypass
/// the guards every markdown write path exists to run.
///
/// # Errors
/// Any I/O failure at tmp-write, fsync, or rename.
pub fn replace_bytes(root: &WorkspaceRoot, rel_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dst = root.0.join(rel_path);
    commit_rename(&stage_file(&dst, bytes)?)
}

/// Append one already-rendered `line` at a page's EOF, atomically (tmp+fsync+
/// rename), creating the page and its parent directories when absent. `fs`
/// renders NOTHING (crate charter) — the caller passes the rendered line and
/// this only lands bytes. `line` is written verbatim followed by one `\n` (the
/// appender owns terminators; a rendered leaf excludes its own).
///
/// # Errors
/// Any I/O failure at mkdir, read, tmp-write, fsync, or rename.
pub fn append_line(root: &WorkspaceRoot, rel_path: &Path, line: &str) -> io::Result<()> {
    let dst = root.0.join(rel_path);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut bytes = read_or_empty(&dst)?;
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    commit_rename(&stage_file(&dst, &bytes)?)
}

/// A two-file commit staged to temp files (written + fsync'd), awaiting the
/// two renames. Separating staging from the renames is what lets the
/// crash-honesty test drive a kill BETWEEN the renames deterministically
/// (§6.5), and what lets the parallel-commits path insert one checksummed
/// `O_EXCL` intent after verify and before the first visible rename
/// (`crates/fs/src/intent.rs`). Each staged file carries the pre-image its
/// new bytes were derived from — the pre-rename verify compares the live
/// destination against it.
pub struct StagedCommit {
    content: StagedFile,
    /// The bytes `content` lands.
    content_new: Vec<u8>,
    /// The content file's validated pre-image (read#2's bytes — what the
    /// sealed spans index). The live destination must still equal this at
    /// commit, or the commit refuses [`write_conflict`].
    content_expected: Vec<u8>,
    receipt: Option<StagedFile>,
    /// The receipt file's stage-time bytes (absent file ⇒ empty). Verified the
    /// same way; absence at commit still equals an empty pre-image (the first
    /// append creates the file).
    receipt_expected: Option<Vec<u8>>,
}

/// One file staged for atomic replace: the temp path holding the new bytes
/// (already fsync'd) and the destination it will be renamed onto.
struct StagedFile {
    tmp: PathBuf,
    dst: PathBuf,
}

/// Stage both files: apply each file's validated span replacements to its
/// PRE-IMAGE bytes (the content pre-image is the caller's `expected_content` —
/// read#2's validated bytes, never a fresh disk read; the receipt pre-image is
/// read here, reconciled against the append's EOF span) and write the result to
/// a fsync'd temp beside the destination. No destination is touched here —
/// staging is entirely off to the side, so a failure (or a crash) before
/// [`StagedCommit::commit`] leaves every real file intact.
///
/// Public so the parallel-commits path can stage outside any exclusion, then
/// reserve, reverify, write the intent, and rename.
///
/// # Errors
/// The same seam-contract, candidate, and I/O failures [`apply_batch`] names.
pub fn stage_batch(
    root: &WorkspaceRoot,
    content_path: &Path,
    receipt_path: Option<&Path>,
    batch: &model::ValidatedBatch,
    expected_content: &[u8],
    candidate: &model::CandidateDocument,
) -> io::Result<StagedCommit> {
    stage_batch_expected(
        root,
        content_path,
        receipt_path,
        batch,
        expected_content,
        None,
        candidate,
    )
}

/// [`stage_batch`] with an explicit byte pre-image for the receipt file
/// (absent file ⇒ `&[]`): refuses [`write_conflict`] if the live receipt
/// bytes changed in content even when the byte length stayed equal.
///
/// # Errors
/// As [`stage_batch`].
pub fn stage_batch_expected(
    root: &WorkspaceRoot,
    content_path: &Path,
    receipt_path: Option<&Path>,
    batch: &model::ValidatedBatch,
    expected_content: &[u8],
    expected_receipt: Option<&[u8]>,
    candidate: &model::CandidateDocument,
) -> io::Result<StagedCommit> {
    // Seam contract, enforced BEFORE any disk write (fail-loud).
    match (receipt_path, batch.receipt()) {
        (Some(rp), Some(_)) if rp == content_path => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path equals content_path: the two-file commit would clobber (§6.5)",
            ));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path presence must match batch.receipt presence",
            ));
        }
        _ => {}
    }

    // Content file: apply the validated span edits verbatim to the VALIDATED
    // pre-image — the spans index exactly these bytes by construction, so
    // the splice can never land in drifted bytes. The live destination is
    // verified against this pre-image at commit, before any rename.
    let content_dst = root.0.join(content_path);
    let content_new = apply_spans(
        expected_content,
        batch.edits().iter().map(|e| (&e.span, e.text.as_str())),
    );

    // The candidate must BE the splice result: the document the caller
    // gated and the bytes this commit lands are one object, or the commit
    // refuses before staging a temp.
    if content_new != candidate.raw().as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate document is not this batch's splice result: the gated \
             document and the landing bytes must be the same object",
        ));
    }

    let content = stage_file(&content_dst, &content_new)?;

    // Receipt file (when named): read pre-batch bytes (absent ⇒ empty, a create),
    // reconcile the append against them, stage. On any failure the already-staged
    // content temp is cleaned up so a failed apply leaves no litter.
    let (receipt, receipt_expected) = match (receipt_path, batch.receipt()) {
        (Some(rp), Some(append)) => {
            let receipt_dst = root.0.join(rp);
            match stage_receipt(&receipt_dst, append, expected_receipt) {
                Ok((staged, old)) => (Some(staged), Some(old)),
                Err(e) => {
                    let _ = fs::remove_file(&content.tmp);
                    return Err(e);
                }
            }
        }
        _ => (None, None),
    };

    Ok(StagedCommit {
        content,
        content_new,
        content_expected: expected_content.to_vec(),
        receipt,
        receipt_expected,
    })
}

/// Stage the receipt file: read its pre-batch bytes (missing ⇒ empty),
/// reconcile the append span (and, when supplied, exact pre-image bytes)
/// against them, and stage the appended bytes.
/// Returns the staged handle plus the pre-image read (the commit's verify
/// baseline). Factored out so content-temp cleanup on error has one site.
///
/// # The append reconcile (receipt half)
/// The append span was computed as `len..len` when the receipt line was
/// rendered — against the receipt file as it stood THEN. A non-empty span is
/// seam misuse (`InvalidInput`); an empty span whose offset no longer equals
/// the live length — or whose live bytes differ from `expected` even at the
/// same length — means the receipt file moved between render and commit — the
/// typed [`write_conflict`] refusal, never a blind splice that would diverge
/// disk from the engine's memo and Delta.
fn stage_receipt(
    receipt_dst: &Path,
    append: &model::ReceiptAppend,
    expected: Option<&[u8]>,
) -> io::Result<(StagedFile, Vec<u8>)> {
    if append.span.start != append.span.end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "receipt append span must be empty (an EOF append), not a replacement",
        ));
    }
    let old = read_or_empty(receipt_dst)?;
    if append.span.start != old.len() || expected.is_some_and(|exp| old.as_slice() != exp) {
        return Err(write_conflict(receipt_dst));
    }
    let new = apply_spans(&old, std::iter::once((&append.span, append.text.as_str())));
    let staged = stage_file(receipt_dst, &new)?;
    Ok((staged, old))
}

/// Read a file's bytes, treating a missing file as empty — the receipt file may
/// not exist before its first entry, and the append then creates it.
fn read_or_empty(path: &Path) -> io::Result<Vec<u8>> {
    match read_regular_nonblock(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Write `bytes` to a fresh temp file beside `dst` (same directory ⇒ same
/// filesystem, so the eventual rename is atomic), fsync it, and hand back the
/// staged handle. The temp name is non-`.md` and dot-prefixed so `walk` and the
/// §12 hash domain both ignore it. This is the ENTIRE write path — nothing is
/// ever written in place.
fn stage_file(dst: &Path, bytes: &[u8]) -> io::Result<StagedFile> {
    #[cfg(any(test, feature = "test-hooks"))]
    run_on_stage_file(dst);
    let tmp = temp_path_for(dst);
    if let Err(e) = write_fsync(&tmp, bytes) {
        let _ = fs::remove_file(&tmp); // hygiene: no orphan temp on a failed stage
        return Err(e);
    }
    Ok(StagedFile {
        tmp,
        dst: dst.to_path_buf(),
    })
}

/// Create `tmp`, write all `bytes`, and fsync so the new bytes are durable
/// BEFORE the rename makes them visible (the "fsync" of tmp+fsync+rename).
fn write_fsync(tmp: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = File::create(tmp)?;
    f.write_all(bytes)?;
    honest_sync(&f)
}

/// A staging path beside `dst`: `<dir>/.<name>.<pid>.<nanos>.<seq>.tmp`. Same
/// directory (atomic rename), dot-prefixed with a `.tmp` extension (outside both
/// the `.md` walk and the dot-segment domain ignore), unique per call.
fn temp_path_for(dst: &Path) -> PathBuf {
    let dir = dst.parent().unwrap_or_else(|| Path::new("."));
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{pid}.{nanos}.{seq}.tmp"))
}

/// Apply disjoint, ascending-sorted byte-span replacements to `old`, returning
/// the new bytes. The spans index `old` (the pre-batch bytes); `model` has
/// already validated disjointness and ordering (§4.4), so this is a single
/// linear pass. Bytes are spliced VERBATIM — `fs` never interprets or reformats
/// content (crate charter).
fn apply_spans<'a>(
    old: &[u8],
    edits: impl Iterator<Item = (&'a model::ByteSpan, &'a str)>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(old.len());
    let mut cursor = 0usize;
    for (span, text) in edits {
        out.extend_from_slice(&old[cursor..span.start]);
        out.extend_from_slice(text.as_bytes());
        cursor = span.end;
    }
    out.extend_from_slice(&old[cursor..]);
    out
}

impl StagedCommit {
    /// Commit both files, the content file first (which COMMITS it), then the
    /// receipt file: [`StagedSet::commit`] with one member. A crash between the
    /// two renames is the STATED §6.5 window.
    ///
    /// # Errors
    /// As [`StagedSet::commit`].
    pub fn commit(self) -> io::Result<()> {
        self.commit_with(Vec::new(), Vec::new())
    }

    /// Commit this batch together with the files its rules edit and create,
    /// as one set: the content file, then `replaces`, then `creates`, the
    /// receipt last.
    ///
    /// # Errors
    /// As [`StagedSet::commit`].
    pub fn commit_with(
        self,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
    ) -> io::Result<()> {
        self.into_set(replaces, creates).commit()
    }

    /// [`Self::commit_with`], deferring deduplicated parent-directory
    /// `fsync(2)`s into [`PendingDirSyncs`] so a write door can flush them
    /// after releasing the shared memo hold while still holding
    /// `.meridian/write.lock`.
    ///
    /// # Errors
    /// As [`StagedSet::commit`].
    pub fn commit_with_defer_dir_sync(
        self,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
    ) -> io::Result<PendingDirSyncs> {
        self.into_set(replaces, creates).commit_defer_dir_sync()
    }

    /// [`Self::commit_with_defer_dir_sync`], routing intermediate durability
    /// barriers and pre-rollback hooks to `on_event` so callers holding
    /// `Mutex<DomainCache>` release it before every `fsync(2)`.
    ///
    /// # Errors
    /// As [`StagedSet::commit_defer_dir_sync_with_hook`].
    pub fn commit_with_defer_dir_sync_with_hook(
        self,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
        on_event: impl FnMut(SetCommitEvent),
    ) -> io::Result<PendingDirSyncs> {
        self.into_set(replaces, creates)
            .commit_defer_dir_sync_with_hook(on_event)
    }

    /// [`Self::commit_with`] with `leading` replacements placed BEFORE the
    /// primary content file in rename order (e.g. a pin anchor promotion that
    /// must land before the pinning page's `meridian-lock` block references
    /// the promoted anchor, keeping the G3 crash window harmless).
    ///
    /// # Errors
    /// As [`StagedSet::commit`].
    pub fn commit_with_leading(
        self,
        leading: Vec<StagedReplace>,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
    ) -> io::Result<()> {
        self.into_set_with_leading(leading, replaces, creates)
            .commit()
    }

    /// [`Self::commit_with_leading`], deferring deduplicated parent-directory
    /// `fsync(2)`s into [`PendingDirSyncs`].
    ///
    /// # Errors
    /// As [`StagedSet::commit`].
    pub fn commit_with_leading_defer_dir_sync(
        self,
        leading: Vec<StagedReplace>,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
    ) -> io::Result<PendingDirSyncs> {
        self.into_set_with_leading(leading, replaces, creates)
            .commit_defer_dir_sync()
    }

    /// [`Self::commit_with_leading_defer_dir_sync`], routing leading promotion
    /// (G3), cross-mount receipt barriers, and pre-rollback hooks to `on_event`
    /// so callers holding `Mutex<DomainCache>` release it before every
    /// `fsync(2)`.
    ///
    /// # Errors
    /// As [`StagedSet::commit_defer_dir_sync_with_hook`].
    pub fn commit_with_leading_defer_dir_sync_with_hook(
        self,
        leading: Vec<StagedReplace>,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
        on_event: impl FnMut(SetCommitEvent),
    ) -> io::Result<PendingDirSyncs> {
        self.into_set_with_leading(leading, replaces, creates)
            .commit_defer_dir_sync_with_hook(on_event)
    }

    fn into_set(self, replaces: Vec<StagedReplace>, creates: Vec<StagedCreate>) -> StagedSet {
        self.into_set_with_leading(Vec::new(), replaces, creates)
    }

    fn into_set_with_leading(
        self,
        leading: Vec<StagedReplace>,
        replaces: Vec<StagedReplace>,
        creates: Vec<StagedCreate>,
    ) -> StagedSet {
        let mut contents = Vec::with_capacity(1 + leading.len() + replaces.len() + creates.len());
        contents.extend(leading.into_iter().filter_map(|mut replace| {
            Some(StagedMember {
                file: replace.file.take()?,
                pre_image: StagedPreImage::Bytes(std::mem::take(&mut replace.expected)),
                new_bytes: std::mem::take(&mut replace.new_bytes),
            })
        }));
        let leading_count = contents.len();
        contents.push(StagedMember {
            file: self.content,
            pre_image: StagedPreImage::Bytes(self.content_expected),
            new_bytes: self.content_new,
        });
        contents.extend(replaces.into_iter().filter_map(|mut replace| {
            Some(StagedMember {
                file: replace.file.take()?,
                pre_image: StagedPreImage::Bytes(std::mem::take(&mut replace.expected)),
                new_bytes: std::mem::take(&mut replace.new_bytes),
            })
        }));
        contents.extend(creates.into_iter().filter_map(|mut create| {
            Some(StagedMember {
                file: create.file.take()?,
                pre_image: StagedPreImage::Absent,
                new_bytes: std::mem::take(&mut create.new_bytes),
            })
        }));
        StagedSet {
            contents,
            leading_count,
            receipt: self.receipt.zip(self.receipt_expected),
        }
    }

    /// Stage and attach a receipt append to a pre-staged content commit.
    /// Used when the content temp was staged outside the commit lock and the
    /// receipt line (which carries the commit-instant `root_before`) is
    /// rendered and staged under the commit lock.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] on a same-file receipt, duplicate
    /// attach, or non-empty append span; [`write_conflict`] when the receipt
    /// file moved; or any I/O failure staging the receipt temp.
    pub fn attach_receipt(
        &mut self,
        root: &WorkspaceRoot,
        receipt_path: &Path,
        append: &model::ReceiptAppend,
    ) -> io::Result<()> {
        self.attach_receipt_inner(root, receipt_path, append, None)
    }

    /// [`Self::attach_receipt`] verifying the live receipt file byte-for-byte
    /// against `expected` (absent file ⇒ `&[]`) so a same-length outside edit
    /// refuses [`write_conflict`] rather than diverging disk from the caller's
    /// memo and Delta.
    ///
    /// # Errors
    /// As [`Self::attach_receipt`].
    pub fn attach_receipt_expected(
        &mut self,
        root: &WorkspaceRoot,
        receipt_path: &Path,
        append: &model::ReceiptAppend,
        expected: &[u8],
    ) -> io::Result<()> {
        self.attach_receipt_inner(root, receipt_path, append, Some(expected))
    }

    fn attach_receipt_inner(
        &mut self,
        root: &WorkspaceRoot,
        receipt_path: &Path,
        append: &model::ReceiptAppend,
        expected: Option<&[u8]>,
    ) -> io::Result<()> {
        if self.receipt.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt already staged on this commit",
            ));
        }
        let receipt_dst = root.0.join(receipt_path);
        if receipt_dst == self.content.dst {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path equals content_path: the two-file commit would clobber (§6.5)",
            ));
        }
        let (staged, old) = stage_receipt(&receipt_dst, append, expected)?;
        self.receipt = Some(staged);
        self.receipt_expected = Some(old);
        Ok(())
    }

    /// Stage and attach a receipt file whose full new bytes and expected
    /// pre-image are already composed (e.g. when a pin promotion and a receipt
    /// append target the same file and must land as one atomic rename).
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] on a same-file receipt or duplicate
    /// attach; or any I/O failure staging the receipt temp.
    pub fn attach_receipt_replace(
        &mut self,
        root: &WorkspaceRoot,
        receipt_path: &Path,
        expected: &[u8],
        new_bytes: &[u8],
    ) -> io::Result<()> {
        if self.receipt.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt already staged on this commit",
            ));
        }
        let receipt_dst = root.0.join(receipt_path);
        if receipt_dst == self.content.dst {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path equals content_path: the two-file commit would clobber (§6.5)",
            ));
        }
        let staged = stage_file(&receipt_dst, new_bytes)?;
        self.receipt = Some(staged);
        self.receipt_expected = Some(expected.to_vec());
        Ok(())
    }

    /// The content destination this commit will rename onto.
    #[must_use]
    pub fn content_dst(&self) -> &Path {
        &self.content.dst
    }

    /// The fsync'd temp holding the new content bytes.
    #[must_use]
    pub fn content_tmp(&self) -> &Path {
        &self.content.tmp
    }

    /// The validated content pre-image (read#2's bytes).
    #[must_use]
    pub fn content_expected(&self) -> &[u8] {
        &self.content_expected
    }

    /// The receipt destination, when this batch carries one.
    #[must_use]
    pub fn receipt_dst(&self) -> Option<&Path> {
        self.receipt.as_ref().map(|s| s.dst.as_path())
    }

    /// The fsync'd receipt temp, when this batch carries one.
    #[must_use]
    pub fn receipt_tmp(&self) -> Option<&Path> {
        self.receipt.as_ref().map(|s| s.tmp.as_path())
    }

    /// The receipt pre-image (absent file ⇒ empty), when this batch carries one.
    #[must_use]
    pub fn receipt_expected(&self) -> Option<&[u8]> {
        self.receipt_expected.as_deref()
    }

    /// Remove the staged temps (hygiene on a refused commit — no litter).
    pub fn discard(&self) {
        let _ = fs::remove_file(&self.content.tmp);
        if let Some(staged) = &self.receipt {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

/// Rename `from` to `to`, refusing with [`io::ErrorKind::AlreadyExists`] when
/// anything is at `to`: the kernel answers both in one step, so a file put
/// there a moment before is never replaced. On a filesystem without that
/// rename the check is a `stat` immediately before a plain one.
///
/// # Errors
/// [`io::ErrorKind::AlreadyExists`] as above; any other failure of the rename.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match rename_exclusive(from, to) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
            ) => {}
        answered => return answered,
    }
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(e) => Err(e),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    #[cfg(target_os = "linux")]
    let answer = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let answer = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if answer == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_exclusive(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

/// Parent directories whose entries were renamed or unlinked and still need
/// their best-effort durability `fsync(2)` (`docs/laws.md` § Amendment — the
/// fsync class). Unique parent directories are deduplicated on insertion, and
/// write doors flush this handle after `close_hold` releases
/// `Mutex<DomainCache>` while still holding `.meridian/write.lock`.
///
/// Dropping an unflushed handle still flushes its recorded directories so an
/// early error return after a visible rename never skips durability.
#[must_use = "flush deferred directory fsyncs after dropping the memo hold"]
#[derive(Debug, Default)]
pub struct PendingDirSyncs {
    dirs: Vec<PathBuf>,
}

/// Mid-commit event delivered to a caller-supplied hook by
/// [`StagedSet::commit_defer_dir_sync_with_hook`] so write doors holding
/// `Mutex<DomainCache>` keep every `fsync(2)` off the shared memo lock.
#[derive(Debug)]
pub enum SetCommitEvent {
    /// An ordering barrier (G3 leading anchor promotion or cross-mount receipt)
    /// must flush prerequisite parent directories before renaming dependent
    /// members.
    Barrier(PendingDirSyncs),
    /// A mid-commit rename or receipt verify failed; the set is about to run
    /// `restore_renamed` (which fsyncs restored files and parent dirs).
    BeforeRollback,
}

impl PendingDirSyncs {
    fn push_parent(&mut self, dst: &Path) {
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        if !parent.as_os_str().is_empty() && !self.dirs.iter().any(|d| d == parent) {
            self.dirs.push(parent.to_path_buf());
        }
    }

    /// Record `dst`'s parent directory at the tail so every prerequisite
    /// directory flushes strictly before this dependent directory while
    /// keeping the list deduplicated.
    fn push_parent_last(&mut self, dst: &Path) {
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        if parent.as_os_str().is_empty() {
            return;
        }
        if let Some(pos) = self.dirs.iter().position(|d| d == parent) {
            self.dirs.remove(pos);
        }
        self.dirs.push(parent.to_path_buf());
    }

    /// Whether any recorded prerequisite directory sits on a different
    /// filesystem (`st_dev`) than `dst`'s parent directory.
    #[cfg(unix)]
    fn has_other_device(&self, dst: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        if self.dirs.is_empty() {
            return false;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if FORCE_CROSS_MOUNT_RECEIPT.with(std::cell::Cell::get) {
            return true;
        }
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        let Ok(dst_dev) = fs::metadata(parent).map(|m| m.dev()) else {
            return true;
        };
        self.dirs
            .iter()
            .any(|dir| !fs::metadata(dir).is_ok_and(|m| m.dev() == dst_dev))
    }

    #[cfg(not(unix))]
    fn has_other_device(&self, dst: &Path) -> bool {
        if self.dirs.is_empty() {
            return false;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if FORCE_CROSS_MOUNT_RECEIPT.with(std::cell::Cell::get) {
            return true;
        }
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        self.dirs.iter().any(|dir| dir != parent)
    }

    /// Flush every recorded unique parent directory once in insertion order
    /// (best-effort `fsync(2)`).
    pub fn flush(mut self) {
        self.flush_inner();
    }

    fn flush_inner(&mut self) {
        let dirs = std::mem::take(&mut self.dirs);
        if dirs.is_empty() {
            return;
        }
        let phase = timing::op::phase("write.dir_sync");
        for dir in dirs {
            fsync_dir(&dir);
        }
        phase.stop();
    }
}

impl Drop for PendingDirSyncs {
    fn drop(&mut self) {
        self.flush_inner();
    }
}

/// Rename a staged temp onto its destination (a POSIX-atomic replace) without
/// syncing the parent directory yet.
fn rename_only(staged: &StagedFile) -> io::Result<()> {
    caller::landed();
    #[cfg(any(test, feature = "test-hooks"))]
    run_before_rename(&staged.dst);
    fs::rename(&staged.tmp, &staged.dst)
}

/// Rename a staged temp onto an absent destination atomically ([`rename_new`],
/// refusing [`io::ErrorKind::AlreadyExists`] in the kernel when anything is
/// already there) without syncing the parent directory yet.
fn rename_new_only(staged: &StagedFile) -> io::Result<()> {
    caller::landed();
    #[cfg(any(test, feature = "test-hooks"))]
    run_before_rename(&staged.dst);
    rename_new(&staged.tmp, &staged.dst)
}

/// Rename a staged temp onto its destination (a POSIX-atomic replace) and
/// best-effort fsync the parent directory so the rename survives a crash.
fn commit_rename(staged: &StagedFile) -> io::Result<()> {
    rename_only(staged)?;
    fsync_dir(staged.dst.parent().unwrap_or_else(|| Path::new(".")));
    Ok(())
}

/// Fsync a directory so a just-completed rename or unlink (a directory
/// metadata change) is durable at the ruled fsync class (`docs/laws.md` §
/// Amendment — the fsync class). Best-effort: the entry is already visible
/// to readers, so a failed directory sync only weakens durability and never
/// turns a committed write into a reported failure. An empty path means the
/// destination carried no parent component (the current directory); there is
/// nothing to sync.
fn fsync_dir(dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    #[cfg(any(test, feature = "test-hooks"))]
    run_on_fsync_dir(dir);
    if let Err(e) = honest_sync_path(dir) {
        timing::say!("fs: dir sync failed after commit on {}: {e}", dir.display());
    }
}

/// The ruled durability class (`docs/laws.md` § Amendment — the fsync
/// class): plain `fsync(2)` on every platform, never
/// `F_FULLFSYNC`. Drive cache is accepted — no power-loss or platter claim.
/// On macOS std's `sync_all`/`sync_data` are `fcntl(F_FULLFSYNC)`, so the
/// class requires `libc::fsync` directly; elsewhere `sync_all` IS
/// `fsync(2)`. Every sync site routes through this (or its path form).
///
/// # Errors
/// The underlying fsync failure.
pub fn honest_sync(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: fsync on a valid fd we own.
        let rc = unsafe { libc::fsync(file.as_raw_fd()) };
        if rc == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

/// [`honest_sync`] on a path. `File::open` works for files and directories
/// alike on Unix; the fd is only used for the sync.
///
/// # Errors
/// Open failure, or the underlying sync failure.
pub fn honest_sync_path(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(err) = take_injected_sync_path_error() {
        return Err(err);
    }
    honest_sync(&File::open(path)?)
}

#[cfg(any(test, feature = "test-hooks"))]
type DirFsyncHook = Box<dyn FnMut(&Path)>;

#[cfg(any(test, feature = "test-hooks"))]
type StageFileHook = Box<dyn FnMut(&Path)>;

#[cfg(any(test, feature = "test-hooks"))]
type BeforeRenameHook = Box<dyn FnMut(&Path)>;

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static ON_FSYNC_DIR: std::cell::RefCell<Option<DirFsyncHook>> =
        const { std::cell::RefCell::new(None) };
    static ON_STAGE_FILE: std::cell::RefCell<Option<StageFileHook>> =
        const { std::cell::RefCell::new(None) };
    static FORCE_CROSS_MOUNT_RECEIPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook run inside `rename_only` / `rename_new_only` right before the
    /// OS rename, so birth-race and mid-commit rollback tests run without
    /// timing sleeps.
    static BEFORE_RENAME: std::cell::RefCell<Option<BeforeRenameHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `body` with [`PendingDirSyncs::has_other_device`] forced true whenever
/// prerequisite content directories are pending, so single-mount unit tests
/// exercise the cross-mount receipt durability barrier deterministically.
#[cfg(any(test, feature = "test-hooks"))]
pub fn with_force_cross_mount_receipt<T>(body: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_CROSS_MOUNT_RECEIPT.with(|cell| cell.set(self.0));
        }
    }
    let prev = FORCE_CROSS_MOUNT_RECEIPT.with(|cell| cell.replace(true));
    let _reset = Reset(prev);
    body()
}

#[cfg(any(test, feature = "test-hooks"))]
fn run_on_fsync_dir(dir: &Path) {
    ON_FSYNC_DIR.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(dir);
        }
    });
}

/// Run `body` with `hook` invoked on each parent-directory `fsync_dir` call on
/// this thread, clearing the slot even on panic. Available only under `test`
/// or the opt-in `test-hooks` dev-dependency feature.
#[cfg(any(test, feature = "test-hooks"))]
pub fn with_on_fsync_dir<T>(hook: impl FnMut(&Path) + 'static, body: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ON_FSYNC_DIR.with(|cell| *cell.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    ON_FSYNC_DIR.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
    body()
}

#[cfg(any(test, feature = "test-hooks"))]
fn run_on_stage_file(dst: &Path) {
    ON_STAGE_FILE.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(dst);
        }
    });
}

/// Run `body` with `hook` invoked on each `stage_file` call (temp write +
/// fsync) on this thread, clearing the slot even on panic. Available only
/// under `test` or the opt-in `test-hooks` dev-dependency feature.
#[cfg(any(test, feature = "test-hooks"))]
pub fn with_on_stage_file<T>(hook: impl FnMut(&Path) + 'static, body: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ON_STAGE_FILE.with(|cell| *cell.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    ON_STAGE_FILE.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
    body()
}

#[cfg(any(test, feature = "test-hooks"))]
fn run_before_rename(dst: &Path) {
    BEFORE_RENAME.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(dst);
        }
    });
}

/// Run `body` with `hook` invoked right before each OS rename on this thread,
/// clearing the slot even on panic. Available only under `test` or the opt-in
/// `test-hooks` dev-dependency feature.
#[cfg(any(test, feature = "test-hooks"))]
pub fn with_before_rename<T>(hook: impl FnMut(&Path) + 'static, body: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_RENAME.with(|cell| *cell.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    BEFORE_RENAME.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
    body()
}

#[cfg(test)]
thread_local! {
    /// Countdown of upcoming [`honest_sync_path`] calls on this thread:
    /// `Some((skip, fail))` lets `skip` calls pass, then fails `fail` calls
    /// with an injected I/O error.
    static INJECT_SYNC_PATH_ERR: std::cell::Cell<Option<(usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn take_injected_sync_path_error() -> Option<io::Error> {
    INJECT_SYNC_PATH_ERR.with(|cell| {
        let (skip, fail) = cell.get()?;
        if skip > 0 {
            cell.set(Some((skip - 1, fail)));
            None
        } else if fail > 0 {
            let left = fail - 1;
            cell.set((left > 0).then_some((0, left)));
            Some(io::Error::other("injected dir fsync failure"))
        } else {
            cell.set(None);
            None
        }
    })
}

// ---------------------------------------------------------------------------
// The set commit (§4.4 set form): N content files + one receipt, sealed
// ---------------------------------------------------------------------------

/// One member of a set commit: a content file, its sealed batch, the validated
/// pre-image the batch's spans index, and the candidate the caller gated.
/// The same per-file contract as [`apply_batch`]'s content half; the receipt
/// never rides a member — it is set-level (one receipt entry names every file).
pub struct SetMember<'a> {
    /// The content file this member lands (workspace-relative).
    pub content_path: &'a Path,
    /// What this member does: edit an existing file, or birth a new one.
    pub payload: SetPayload<'a>,
}

/// One set member's write shape (armed-plane Part A2: births ride the same
/// sealed set as edits — validate-all-then-apply covers both).
pub enum SetPayload<'a> {
    /// Edit an existing file: splice the sealed batch over its pre-image.
    Edit {
        /// The sealed batch — `receipt` MUST be `None` (set-level receipt only).
        batch: &'a model::ValidatedBatch,
        /// The exact pre-image bytes the batch's spans index (read#2's bytes).
        expected_content: &'a [u8],
        /// The sealed candidate — must BE this member's splice result.
        candidate: &'a model::CandidateDocument,
    },
    /// Replace an existing file with pre-sealed candidate bytes against an
    /// explicit pre-image (used when a member carries a folded pin promotion,
    /// so disk holds pre-promotion bytes while the candidate holds promotion +
    /// batch).
    Replace {
        /// The exact pre-image bytes currently on disk.
        expected_content: &'a [u8],
        /// The sealed candidate bytes to land.
        candidate: &'a model::CandidateDocument,
    },
    /// Birth a new file: the destination must be ABSENT at verify (occupied ⇒
    /// the whole set refuses `write_conflict`), and rollback of a renamed
    /// birth is removal (its pre-image is absence).
    Birth {
        /// The newborn's full bytes.
        candidate: &'a model::CandidateDocument,
    },
}

/// Commit a SET of content files plus one optional receipt append in one
/// sealed batch: stage all, verify all pre-images, then rename member order,
/// receipt LAST. Validation and verification run whole-set-first, so any
/// refusal lands NOTHING (the §4.4 set law: validate-all-then-apply).
///
/// # Rollback — in-memory pre-images, no journal (ruling 2026-08-14)
/// A rename FAILURE mid-sequence (process alive), or a member another writer
/// saved after the whole-set verify, restores every member already renamed
/// from its held pre-image bytes — the same tmp+fsync+rename discipline, run
/// backwards — and the error names the member that failed. A renamed member
/// another writer has saved since is left as that writer saved it.
/// There is NO journal file: "effect-less script should be only in memory
/// state, simple is better" (the ruling superseding the §6.5 set-journal
/// draft). A CRASH mid-rename-sequence is therefore an accepted rare window —
/// stated like the single-commit §6.5 window: every file is still
/// fully-old-or-fully-new (atomic renames, never torn), a cold rebuild yields
/// the correct root of whatever landed, and receipt-rename-LAST keeps §6.6
/// honest — a resolvable receipt anchor still implies the whole set landed.
///
/// # Seam contract (enforced fail-loud, `InvalidInput` before any byte)
/// Two or more members; content paths pairwise distinct; the receipt path
/// distinct from every content path; every member's `batch.receipt()` is `None`
/// (the set receipt is passed set-level, never per member); each member's
/// candidate is its batch's splice result.
///
/// # Errors
/// Seam violations (`InvalidInput`), the typed [`write_conflict`] refusal
/// (any live destination ≠ its pre-image — nothing of the set stays landed,
/// save under another writer's later save), or I/O failure at a stage, fsync,
/// or rename step (with the restore outcome named).
pub fn apply_set(
    root: &WorkspaceRoot,
    members: &[SetMember<'_>],
    receipt: Option<(&Path, &model::ReceiptAppend)>,
) -> io::Result<()> {
    stage_set(root, members, receipt)?.commit()
}

/// A staged set commit: every content temp plus the optional receipt temp,
/// each carrying the pre-image its verify compares against. Separated from
/// the renames so the rollback/crash tests can drive failure between staging
/// and each rename deterministically (the [`StagedCommit`] precedent).
pub struct StagedSet {
    /// The staged members, in member order.
    contents: Vec<StagedMember>,
    /// Number of leading prerequisite members (e.g. G3 pin anchor promotions)
    /// whose parent directories must be synced before renaming subsequent
    /// dependent members.
    leading_count: usize,
    /// The receipt temp and its stage-time pre-image (absent file ⇒ empty).
    receipt: Option<(StagedFile, Vec<u8>)>,
}

/// One staged member of a set.
struct StagedMember {
    file: StagedFile,
    pre_image: StagedPreImage,
    /// The bytes `file` lands: a rollback undoes the member only while its
    /// destination still holds them.
    new_bytes: Vec<u8>,
}

impl StagedMember {
    /// Refuse [`write_conflict`] unless the destination still is the
    /// pre-image: the same bytes for an edit (gone ⇒ conflict — read#2 saw a
    /// real file), nothing at all for a birth (file, dir or symlink ⇒
    /// conflict).
    fn verify_pre_image(&self) -> io::Result<()> {
        let dst = &self.file.dst;
        let unmoved = match &self.pre_image {
            StagedPreImage::Bytes(expected) => holds(dst, expected)?,
            StagedPreImage::Absent => fs::symlink_metadata(dst).is_err(),
        };
        if unmoved {
            Ok(())
        } else {
            Err(write_conflict(dst))
        }
    }

    /// The member changes nothing (a run step's completion receipt rides on
    /// such a batch): the file is verified like any other and then left alone,
    /// so its mtime and inode stay.
    fn unchanged(&self) -> bool {
        matches!(&self.pre_image, StagedPreImage::Bytes(bytes) if *bytes == self.new_bytes)
    }

    /// Verify the destination, then rename the staged bytes onto it without
    /// syncing the parent directory yet. Returns `Some(dst)` when a rename
    /// landed (so the caller records its parent for deferred deduplicated
    /// `fsync_dir`) and `None` when the member was unchanged.
    fn land_without_dir_sync(&self) -> io::Result<Option<&Path>> {
        self.verify_pre_image()?;
        if self.unchanged() {
            fs::remove_file(&self.file.tmp)?;
            return Ok(None);
        }
        match &self.pre_image {
            StagedPreImage::Bytes(_) => rename_only(&self.file)?,
            StagedPreImage::Absent => rename_new_only(&self.file).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    write_conflict(&self.file.dst)
                } else {
                    e
                }
            })?,
        }
        Ok(Some(&self.file.dst))
    }

    /// Put the pre-image back. `Ok(false)` leaves the destination alone: it no
    /// longer holds this set's bytes, another writer has saved it since.
    fn restore(&self) -> io::Result<bool> {
        let dst = &self.file.dst;
        match &self.pre_image {
            StagedPreImage::Bytes(bytes) => {
                // Staged first: the compare sits right before the rename.
                let back = stage_file(dst, bytes)?;
                let outcome = match holds(dst, &self.new_bytes) {
                    Ok(true) => commit_rename(&back).map(|()| true),
                    other => other,
                };
                if !matches!(outcome, Ok(true)) {
                    let _ = fs::remove_file(&back.tmp);
                }
                outcome
            }
            // A birth's pre-image is absence — restore is removal.
            StagedPreImage::Absent => {
                if !holds(dst, &self.new_bytes)? {
                    return Ok(false);
                }
                fs::remove_file(dst).map(|()| true)
            }
        }
    }
}

/// Does the file at `path` hold exactly `bytes`? A missing file does not.
fn holds(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    match read_regular_nonblock(path) {
        Ok(live) => Ok(live == bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// One staged member's validated pre-image: the exact bytes an edit splices
/// over, or ABSENCE for a birth (occupied at verify ⇒ conflict; rollback of a
/// renamed birth is removal).
enum StagedPreImage {
    Bytes(Vec<u8>),
    Absent,
}

fn validate_set_contract(members: &[SetMember<'_>], receipt_path: Option<&Path>) -> io::Result<()> {
    if members.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a set commit takes two or more content members; one file is apply_batch's path",
        ));
    }
    for (i, m) in members.iter().enumerate() {
        if let SetPayload::Edit { batch, .. } = &m.payload
            && batch.receipt().is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a set member's batch must not carry a receipt append: the set receipt is \
                 set-level (one receipt entry names every file)",
            ));
        }
        if members[..i]
            .iter()
            .any(|p| p.content_path == m.content_path)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "set content paths must be pairwise distinct: `{}` appears twice",
                    m.content_path.display()
                ),
            ));
        }
        if let Some(rp) = receipt_path
            && rp == m.content_path
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path equals a set content path: the receipt rename would clobber (§6.5)",
            ));
        }
    }
    Ok(())
}

/// Stage a whole set: seam contract first, then apply each member's sealed
/// spans to its pre-image and stage the result, then stage the receipt
/// append. A failure anywhere discards every temp already staged — staging is
/// entirely off to the side, so no destination is touched.
///
/// # Errors
/// A seam violation (`InvalidInput`), the typed [`write_conflict`] refusal of
/// a moved receipt file, or an I/O failure staging a temp.
pub fn stage_set(
    root: &WorkspaceRoot,
    members: &[SetMember<'_>],
    receipt: Option<(&Path, &model::ReceiptAppend)>,
) -> io::Result<StagedSet> {
    stage_set_inner(
        root,
        members,
        receipt.map(|(rp, append)| (rp, append, None)),
    )
}

/// [`stage_set`] with an explicit byte pre-image for the receipt file (absent
/// file ⇒ `&[]`): refuses [`write_conflict`] on any live byte change, even at
/// the same length.
///
/// # Errors
/// As [`stage_set`].
pub fn stage_set_expected(
    root: &WorkspaceRoot,
    members: &[SetMember<'_>],
    receipt: Option<(&Path, &model::ReceiptAppend, &[u8])>,
) -> io::Result<StagedSet> {
    stage_set_inner(
        root,
        members,
        receipt.map(|(rp, append, expected)| (rp, append, Some(expected))),
    )
}

fn stage_set_inner(
    root: &WorkspaceRoot,
    members: &[SetMember<'_>],
    receipt: Option<(&Path, &model::ReceiptAppend, Option<&[u8]>)>,
) -> io::Result<StagedSet> {
    validate_set_contract(members, receipt.map(|(rp, _, _)| rp))?;

    let mut contents: Vec<StagedMember> = Vec::with_capacity(members.len());
    let discard_staged = |contents: &[StagedMember]| {
        for member in contents {
            let _ = fs::remove_file(&member.file.tmp);
        }
    };
    for m in members {
        let (new_bytes, pre_image) = match &m.payload {
            SetPayload::Edit {
                batch,
                expected_content,
                candidate,
            } => {
                let new_bytes = apply_spans(
                    expected_content,
                    batch.edits().iter().map(|e| (&e.span, e.text.as_str())),
                );
                if new_bytes != candidate.raw().as_bytes() {
                    discard_staged(&contents);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "candidate document is not this batch's splice result for `{}`: the gated \
                             document and the landing bytes must be the same object",
                            m.content_path.display()
                        ),
                    ));
                }
                (new_bytes, StagedPreImage::Bytes(expected_content.to_vec()))
            }
            SetPayload::Replace {
                expected_content,
                candidate,
            } => (
                candidate.raw().as_bytes().to_vec(),
                StagedPreImage::Bytes(expected_content.to_vec()),
            ),
            SetPayload::Birth { candidate } => {
                // A birth stages into a possibly fresh subtree.
                if let Some(parent) = root.0.join(m.content_path).parent()
                    && let Err(e) = fs::create_dir_all(parent)
                {
                    discard_staged(&contents);
                    return Err(e);
                }
                (candidate.raw().as_bytes().to_vec(), StagedPreImage::Absent)
            }
        };
        match stage_file(&root.0.join(m.content_path), &new_bytes) {
            Ok(file) => contents.push(StagedMember {
                file,
                pre_image,
                new_bytes,
            }),
            Err(e) => {
                discard_staged(&contents);
                return Err(e);
            }
        }
    }

    let receipt = match receipt {
        Some((rp, append, expected)) => match stage_receipt(&root.0.join(rp), append, expected) {
            Ok((staged, old)) => Some((staged, old)),
            Err(e) => {
                discard_staged(&contents);
                return Err(e);
            }
        },
        None => None,
    };

    Ok(StagedSet {
        contents,
        leading_count: 0,
        receipt,
    })
}

/// One pre-staged member for [`StagedSet::from_staged`], preserving the
/// caller's request order across mixed edits and births.
pub enum StagedEntry {
    /// Replace an existing file (staged via [`stage_replace`]).
    Replace(StagedReplace),
    /// Birth a new file (staged via [`stage_create`] or
    /// [`stage_create_if_parent_exists`]).
    Create(StagedCreate),
}

/// How many multi-file [`StagedSet::commit`] rename sequences are currently
/// between their first rename and completion in this process.
static ACTIVE_SET_COMMITS: AtomicUsize = AtomicUsize::new(0);

/// Number of multi-file [`StagedSet::commit`] rename loops currently in flight
/// in this process. Used by daemon shutdown (`end_commits`) so a planned stop
/// never ends the process between two renames of a set.
#[must_use]
pub fn active_set_commits() -> usize {
    ACTIVE_SET_COMMITS.load(Ordering::Acquire)
}

struct ActiveSetCommitGuard;

impl ActiveSetCommitGuard {
    fn enter() -> Self {
        ACTIVE_SET_COMMITS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveSetCommitGuard {
    fn drop(&mut self) {
        ACTIVE_SET_COMMITS.fetch_sub(1, Ordering::Release);
    }
}

impl StagedSet {
    /// Assemble a [`StagedSet`] from caller-staged [`StagedEntry`] members in
    /// request order, reusing [`Self::commit`]'s per-member pre-rename verify
    /// and safe in-memory rollback. Unlike [`stage_set`], this admits any
    /// non-empty batch (one or more members) and carries no receipt.
    #[must_use]
    pub fn from_staged(entries: Vec<StagedEntry>) -> Self {
        let contents = entries
            .into_iter()
            .filter_map(|entry| match entry {
                StagedEntry::Replace(mut replace) => Some(StagedMember {
                    file: replace.file.take()?,
                    pre_image: StagedPreImage::Bytes(std::mem::take(&mut replace.expected)),
                    new_bytes: std::mem::take(&mut replace.new_bytes),
                }),
                StagedEntry::Create(mut create) => Some(StagedMember {
                    file: create.file.take()?,
                    pre_image: StagedPreImage::Absent,
                    new_bytes: std::mem::take(&mut create.new_bytes),
                }),
            })
            .collect();
        Self {
            contents,
            leading_count: 0,
            receipt: None,
        }
    }

    /// Commit the set: verify every live destination still equals its
    /// pre-image (refuse [`write_conflict`] with nothing landed), then rename
    /// member order, receipt last, each compared once more right before its
    /// own rename, and finally best-effort fsync each unique parent directory
    /// once. A conflict or a rename failure restores every member already
    /// renamed from its held pre-image (in-memory rollback — no journal,
    /// ruling 2026-08-14), except one that another writer has saved since; a
    /// crash mid-sequence is the stated set window (see [`apply_set`]).
    ///
    /// # Errors
    /// [`write_conflict`] when a destination drifted, or the rename failure
    /// with its restore outcome named.
    pub fn commit(self) -> io::Result<()> {
        self.commit_defer_dir_sync()?.flush();
        Ok(())
    }

    /// [`Self::commit`], deferring deduplicated parent-directory `fsync(2)`s
    /// into [`PendingDirSyncs`] so a write door can run all renames inside the
    /// memo hold and flush unique parent directories immediately after
    /// releasing `Mutex<DomainCache>` (still under `.meridian/write.lock`).
    ///
    /// # Errors
    /// As [`Self::commit`].
    pub fn commit_defer_dir_sync(self) -> io::Result<PendingDirSyncs> {
        self.commit_stepped_with_hook(
            |_| {},
            |event| {
                if let SetCommitEvent::Barrier(syncs) = event {
                    syncs.flush();
                }
            },
        )
    }

    /// [`Self::commit_defer_dir_sync`], routing intermediate durability
    /// barriers and pre-rollback hooks to `on_event` so callers holding
    /// `Mutex<DomainCache>` drop the memo lock around every `fsync(2)` and
    /// unconditionally re-acquire the raw mutex afterwards without aborting an
    /// in-flight commit.
    ///
    /// # Errors
    /// As [`Self::commit`].
    pub fn commit_defer_dir_sync_with_hook(
        self,
        on_event: impl FnMut(SetCommitEvent),
    ) -> io::Result<PendingDirSyncs> {
        self.commit_stepped_with_hook(|_| {}, on_event)
    }

    /// [`Self::commit`] with `before_step` called ahead of each step: step `i`
    /// renames member `i`, the step after the last member renames the receipt.
    /// The tests put another writer's save between two renames through it.
    #[cfg(test)]
    fn commit_stepped(self, before_step: impl FnMut(usize)) -> io::Result<()> {
        self.commit_stepped_with_hook(before_step, |event| {
            if let SetCommitEvent::Barrier(syncs) = event {
                syncs.flush();
            }
        })?
        .flush();
        Ok(())
    }

    fn commit_stepped_with_hook(
        mut self,
        mut before_step: impl FnMut(usize),
        mut on_event: impl FnMut(SetCommitEvent),
    ) -> io::Result<PendingDirSyncs> {
        if let Err(conflict) = self.verify_pre_images() {
            self.discard();
            return Err(conflict);
        }
        let _active_set_commit = ActiveSetCommitGuard::enter();
        let mut syncs = PendingDirSyncs::default();
        let mut any_renamed = false;
        for i in 0..self.contents.len() {
            if i == self.leading_count && self.leading_count > 0 && !syncs.dirs.is_empty() {
                // Leading anchor promotion barrier (G3): make promoted target
                // directories durable before renaming the dependent pinning page.
                let barrier_syncs = std::mem::take(&mut syncs);
                on_event(SetCommitEvent::Barrier(barrier_syncs));
            }
            before_step(i);
            let member = &self.contents[i];
            match member.land_without_dir_sync() {
                Ok(Some(dst)) => {
                    any_renamed = true;
                    syncs.push_parent(dst);
                }
                Ok(None) => {}
                Err(e) => {
                    syncs.dirs.clear();
                    if any_renamed {
                        on_event(SetCommitEvent::BeforeRollback);
                    }
                    let restore = self.restore_renamed(i);
                    self.discard();
                    return Err(rollback_error(
                        &e,
                        &member.file.dst,
                        "content rename",
                        &restore,
                    ));
                }
            }
        }
        // ┄┄ stated set window: a crash between here and the receipt rename
        // lands content-without-receipt for the whole set — §6.6 stays honest
        // (no resolvable anchor ⇒ the caller cannot mistake it for landed) ┄┄
        before_step(self.contents.len());
        if let Some((staged, _)) = &self.receipt {
            if syncs.has_other_device(&staged.dst) {
                let barrier_syncs = std::mem::take(&mut syncs);
                on_event(SetCommitEvent::Barrier(barrier_syncs));
            }
            if let Err(e) = self.verify_receipt().and_then(|()| rename_only(staged)) {
                syncs.dirs.clear();
                if any_renamed {
                    on_event(SetCommitEvent::BeforeRollback);
                }
                let restore = self.restore_renamed(self.contents.len());
                self.discard();
                return Err(rollback_error(&e, &staged.dst, "receipt rename", &restore));
            }
            syncs.push_parent_last(&staged.dst);
        }
        self.contents.clear();
        self.receipt = None;
        Ok(syncs)
    }

    /// The pre-rename verify, whole set: every content destination must still
    /// hold its validated pre-image, and the receipt destination its
    /// stage-time bytes. It runs BEFORE the first rename, so a refusal here
    /// commits nothing.
    fn verify_pre_images(&self) -> io::Result<()> {
        for member in &self.contents {
            member.verify_pre_image()?;
        }
        self.verify_receipt()
    }

    /// The receipt destination, when the set has one, still holds its
    /// stage-time bytes (absent ⇒ empty).
    fn verify_receipt(&self) -> io::Result<()> {
        if let Some((staged, expected)) = &self.receipt
            && read_or_empty(&staged.dst)? != *expected
        {
            return Err(write_conflict(&staged.dst));
        }
        Ok(())
    }

    /// Restore the first `renamed` members to their held pre-images — stage
    /// the pre-image bytes and rename them back, the same atomic discipline.
    /// Best-effort: a member whose restore itself fails, and one left to the
    /// writer who saved it since, are reported, never silently ambiguous.
    fn restore_renamed(&self, renamed: usize) -> RestoreOutcome {
        let mut outcome = RestoreOutcome::default();
        for member in self.contents[..renamed].iter().rev() {
            if member.unchanged() {
                continue;
            }
            let dst = member.file.dst.display().to_string();
            match member.restore() {
                Ok(true) => outcome.restored.push(dst),
                Ok(false) => outcome.left.push(dst),
                Err(e) => outcome.failed.push(format!("{dst} ({e})")),
            }
        }
        outcome
    }

    /// Prepend an already-staged [`StagedReplace`] (possibly from another
    /// workspace root, such as a cross-root pin promotion) ahead of the set's
    /// content members so pre-image verification and rollback cover it
    /// atomically and its rename lands before any member referencing it.
    pub fn prepend_replace(&mut self, mut replace: StagedReplace) {
        if let Some(file) = replace.file.take() {
            self.contents.insert(
                0,
                StagedMember {
                    file,
                    pre_image: StagedPreImage::Bytes(std::mem::take(&mut replace.expected)),
                    new_bytes: std::mem::take(&mut replace.new_bytes),
                },
            );
            self.leading_count += 1;
        }
    }

    /// Stage and attach a receipt file whose full new bytes and expected
    /// pre-image are already composed (e.g. when a pin promotion and a receipt
    /// append target the same file and must land as one atomic rename).
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] on a duplicate receipt or a receipt
    /// colliding with a content member; or any I/O failure staging the temp.
    pub fn attach_receipt_replace(
        &mut self,
        root: &WorkspaceRoot,
        receipt_path: &Path,
        expected: &[u8],
        new_bytes: &[u8],
    ) -> io::Result<()> {
        if self.receipt.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt already staged on this set",
            ));
        }
        let receipt_dst = root.0.join(receipt_path);
        if self.contents.iter().any(|m| m.file.dst == receipt_dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "receipt_path equals a set content path: the receipt rename would clobber (§6.5)",
            ));
        }
        let staged = stage_file(&receipt_dst, new_bytes)?;
        self.receipt = Some((staged, expected.to_vec()));
        Ok(())
    }

    /// Remove every staged temp still on disk (hygiene — no litter). Renamed
    /// temps are already gone; `remove_file` on them is a no-op error, ignored.
    pub fn discard(&self) {
        for member in &self.contents {
            let _ = fs::remove_file(&member.file.tmp);
        }
        if let Some((staged, _)) = &self.receipt {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

impl Drop for StagedSet {
    fn drop(&mut self) {
        self.discard();
    }
}

/// What an in-memory rollback managed to undo, for the loud error.
#[derive(Default)]
struct RestoreOutcome {
    restored: Vec<String>,
    /// Saved by another writer after this set renamed them, and left so.
    left: Vec<String>,
    failed: Vec<String>,
}

/// The loud rollback error: names the rename that failed, what was restored,
/// what was left to another writer, and — when a restore itself failed —
/// exactly which files remain in their NEW state, so recovery is a statement,
/// never a guess. A [`write_conflict`] stays one ([`is_write_conflict`]) only
/// when every already-renamed member was restored cleanly (`failed` and `left`
/// both empty): "re-read and retry" is not the way out when a restore failed
/// or another writer's save may already carry this set's edit.
fn rollback_error(
    cause: &io::Error,
    dst: &Path,
    step: &str,
    restore: &RestoreOutcome,
) -> io::Error {
    let mut undone = Vec::new();
    if !restore.restored.is_empty() {
        undone.push(format!(
            "Rolled back to pre-images: {}.",
            restore.restored.join(", ")
        ));
    }
    if !restore.left.is_empty() {
        undone.push(format!(
            "Left as another writer saved them after this set had renamed them, so they may \
             hold this set's edit too — inspect them before re-planning rather than blindly \
             retrying: {}.",
            restore.left.join(", ")
        ));
    }
    if !restore.failed.is_empty() {
        undone.push(format!(
            "ROLLBACK INCOMPLETE — these files hold the NEW bytes and their restore \
             failed: {}. Restore them from the receipt-less new state or re-run the \
             set once the cause clears.",
            restore.failed.join(", ")
        ));
    }
    if undone.is_empty() {
        undone.push("No member had renamed yet — nothing landed.".to_string());
    }
    let undone = undone.join(" ");
    if is_write_conflict(cause) && restore.failed.is_empty() && restore.left.is_empty() {
        return io::Error::other(WriteConflict {
            path: dst.to_path_buf(),
            undone: Some(undone),
        });
    }
    let cause_summary = match write_conflict_path(cause) {
        Some(path) => format!(
            "{} changed on disk between validate and commit",
            path.display()
        ),
        None => cause.to_string(),
    };
    io::Error::new(
        cause.kind(),
        format!(
            "commit failed at the {step} for `{}`: {cause_summary}. {undone}",
            dst.display()
        ),
    )
}

/// Filesystem watcher: the DETECTION primitive — a §12
/// domain baseline plus byte-level change classification against a fresh
/// snapshot. The watcher detects; root folding is `model`'s, Delta emission
/// is the serving host's, and hook *dispatch* (running agent work on change)
/// stays Go — Rust never executes agent work.
/// One retained baseline member: its bytes at the baseline plus their §12.2
/// leaf digest — the digest is what a memo-served leaf set diffs against
/// ([`Watcher::diff_leaves`]), computed ONCE when the entry lands.
#[derive(Debug, Clone)]
struct BaselineEntry {
    identity: model::bytes::ByteIdentity,
    body: BaselineBody,
}

#[derive(Debug, Clone)]
enum BaselineBody {
    Memory(model::bytes::SharedBytes),
    Retained(Arc<dyn model::bytes::RetainedBytes>),
}

impl BaselineEntry {
    fn pin(&self) -> io::Result<Box<dyn model::bytes::ByteLease>> {
        let lease: Box<dyn model::bytes::ByteLease> = match &self.body {
            BaselineBody::Memory(bytes) => Box::new(bytes.clone()),
            BaselineBody::Retained(source) => {
                if source.identity() != self.identity {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "retained baseline identity changed",
                    ));
                }
                source.pin()?
            }
        };
        if lease.bytes().len() as u64 != self.identity.len
            || model::leaf_digest(lease.bytes()) != self.identity.digest
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "retained baseline bytes do not match their identity",
            ));
        }
        Ok(lease)
    }
}

/// Fully prepared baseline entries, or retired entries to release after the
/// host publishes its complete ring/root/scope transition. Owns no live-path
/// lookup and cannot acquire new backing during commit.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct PreparedBaseline(BTreeMap<String, BaselineEntry>);

/// Owned candidate bytes paired with their caller-verified leaf digests.
pub type BaselineBytes = BTreeMap<String, (Vec<u8>, [u8; 32])>;

#[derive(Debug)]
pub struct Watcher {
    _root: WorkspaceRoot,
    baseline: Option<BTreeMap<String, BaselineEntry>>,
    baseline_entries_bytes: usize,
    retention: Option<Arc<dyn model::bytes::ByteRetention>>,
}

/// One detection cycle's byte-level classification: paths gone from the
/// baseline, paths new on disk, and paths whose bytes moved — each with the
/// bytes both tenses need. Classification only; meaning (rename ruling,
/// Delta facts) is the caller's.
#[derive(Debug, Default)]
pub struct WatchChanges {
    /// `(path, baseline bytes)` — in the baseline, absent from the snapshot.
    pub removed: Vec<(String, Vec<u8>)>,
    /// `(path, snapshot bytes)` — on disk, absent from the baseline.
    pub added: Vec<(String, Vec<u8>)>,
    /// `(path, baseline bytes, snapshot bytes)` — present in both, bytes differ.
    pub modified: Vec<(String, Vec<u8>, Vec<u8>)>,
}

/// A digest-grain diff of the current leaf view against the watcher's
/// baseline ([`Watcher::diff_leaves`]): which paths must be READ to tell
/// the change, and which departed. Movers only — an unmoved digest proves
/// unmoved bytes, so nothing else is touched (merkle-spec §6.7, the watch
/// plane off the resident memo).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LeafDiff {
    /// In the baseline, absent from the leaf view.
    pub removed: Vec<String>,
    /// In the leaf view, absent from the baseline.
    pub added: Vec<String>,
    /// Present in both, digest moved.
    pub changed: Vec<String>,
}

impl LeafDiff {
    /// Nothing moved at the digest grain.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty() && self.changed.is_empty()
    }
}

fn entry_heap(path_capacity: usize, entry: &BaselineEntry) -> usize {
    let BaselineEntry { identity: _, body } = entry;
    path_capacity.saturating_add(match body {
        BaselineBody::Memory(raw) => raw.heap_bytes(),
        BaselineBody::Retained(handle) => model::allocation::arc_dyn_bytes(&**handle),
    })
}

/// The map's nodes, each path, and each body's buffer or handle.
fn entries_heap(entries: &BTreeMap<String, BaselineEntry>) -> usize {
    let nodes = model::allocation::btree_bytes::<String, BaselineEntry>(entries.len());
    entries.iter().fold(nodes, |bytes, (path, entry)| {
        bytes.saturating_add(entry_heap(path.capacity(), entry))
    })
}

fn diff_baseline_entries(
    baseline: &BTreeMap<String, BaselineEntry>,
    leaves: &BTreeMap<String, [u8; 32]>,
) -> LeafDiff {
    let mut diff = LeafDiff::default();
    for (path, entry) in baseline {
        match leaves.get(path) {
            None => diff.removed.push(path.clone()),
            Some(fresh) if fresh != &entry.identity.digest => diff.changed.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in leaves.keys() {
        if !baseline.contains_key(path) {
            diff.added.push(path.clone());
        }
    }
    diff
}

impl PreparedBaseline {
    /// Add a member whose bytes the host already holds in memory, sharing
    /// that allocation. Its identity is the digest of those very bytes.
    pub fn insert_memory(&mut self, path: String, bytes: model::bytes::SharedBytes) {
        let identity = model::bytes::ByteSource::identity(&bytes);
        let body = BaselineBody::Memory(bytes);
        self.0.insert(path, BaselineEntry { identity, body });
    }

    /// Add a member whose exact version the host already retains, under the
    /// identity that version carries.
    pub fn insert_retained(&mut self, path: String, source: Arc<dyn model::bytes::RetainedBytes>) {
        let identity = source.identity();
        let body = BaselineBody::Retained(source);
        self.0.insert(path, BaselineEntry { identity, body });
    }

    /// Compare a complete prepared membership in key order without tree lookups.
    #[must_use]
    pub fn matches_leaves(&self, leaves: &BTreeMap<String, [u8; 32]>) -> bool {
        self.0.len() == leaves.len()
            && self
                .0
                .iter()
                .zip(leaves)
                .all(|((path, entry), (live_path, digest))| {
                    path == live_path && entry.identity.digest == *digest
                })
    }

    /// Compare only descriptor digests; no retained body is read.
    #[must_use]
    pub fn diff_leaves(&self, leaves: &BTreeMap<String, [u8; 32]>) -> LeafDiff {
        diff_baseline_entries(&self.0, leaves)
    }

    /// Keep only candidates selected by the verified leaf view. This mutates
    /// an unpublished snapshot, never the live watcher baseline.
    pub fn retain_matching(&mut self, leaves: &BTreeMap<String, [u8; 32]>) {
        self.0
            .retain(|path, entry| leaves.get(path) == Some(&entry.identity.digest));
    }

    /// The members whose digest is the one `leaves` names, and the rest: the
    /// caller releases those once it holds no lock.
    pub fn split_matching(self, leaves: &BTreeMap<String, [u8; 32]>) -> (Self, Self) {
        let (matching, rest) = self
            .0
            .into_iter()
            .partition(|(path, entry)| leaves.get(path) == Some(&entry.identity.digest));
        (Self(matching), Self(rest))
    }

    /// Requested heap these members own, as [`Watcher::heap_bytes`] counts
    /// them. A body shared with a watcher is counted in both.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        entries_heap(&self.0)
    }

    /// Add already-prepared replacements to an unpublished snapshot.
    pub fn extend(&mut self, replacements: Self) {
        // Insert only movers; BTreeMap::append rebuilds the entire tree when
        // both maps are nonempty, turning a single raced member into O(corpus)
        // allocation work under the flock.
        self.0.extend(replacements.0);
    }

    /// Materialize selected candidates for rebinding to another provider.
    /// The normal matching-provider priming path never needs this copy.
    ///
    /// # Errors
    /// A selected candidate's bytes cannot be read and verified.
    pub fn into_bytes(self) -> io::Result<BaselineBytes> {
        self.0
            .into_iter()
            .map(|(path, entry)| {
                let bytes = entry.pin()?.bytes().to_vec();
                Ok((path, (bytes, entry.identity.digest)))
            })
            .collect()
    }

    /// The digest and length of one member's body, without reading it.
    #[must_use]
    pub fn identity(&self, path: &str) -> Option<model::bytes::ByteIdentity> {
        self.0.get(path).map(|entry| entry.identity)
    }

    /// Hold `path` as `other` does: its handle, no bytes. Without effect when
    /// `other` lacks it.
    pub fn share(&mut self, other: &Self, path: &str) {
        if let Some(entry) = other.0.get(path) {
            self.0.insert(path.to_owned(), entry.clone());
        }
    }

    /// Lease one retained member's bytes from this prepared/cloned set without
    /// touching a live [`Watcher`]. Absence means absent membership only.
    ///
    /// # Errors
    /// Backing or admission fails, or the loaded identity disagrees.
    pub fn pin_bytes(&self, path: &str) -> io::Result<Option<Box<dyn model::bytes::ByteLease>>> {
        self.0.get(path).map(BaselineEntry::pin).transpose()
    }
}

impl Watcher {
    /// Requested heap this watcher owns: its root path and the baseline map
    /// (node storage an upper bound, [`model::allocation::btree_bytes`]) with
    /// each path and body handle. An in-memory body's raw buffer is counted
    /// here; a retained body's handle allocation is, its bytes are its
    /// provider's. The provider itself is shared and not counted.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn heap_bytes(&self) -> usize {
        let Watcher {
            _root: root,
            baseline,
            baseline_entries_bytes,
            retention: _,
        } = self;
        let mut bytes = root.0.capacity();
        if let Some(baseline) = baseline {
            bytes = bytes
                .saturating_add(model::allocation::btree_bytes::<String, BaselineEntry>(
                    baseline.len(),
                ))
                .saturating_add(*baseline_entries_bytes);
        }
        bytes
    }

    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Watcher {
            _root: root,
            baseline: None,
            baseline_entries_bytes: 0,
            retention: None,
        }
    }

    /// An unprimed watcher whose baseline versions use the supplied backing.
    #[must_use]
    pub fn with_retention(
        root: WorkspaceRoot,
        retention: Arc<dyn model::bytes::ByteRetention>,
    ) -> Self {
        Self {
            retention: Some(retention),
            ..Self::new(root)
        }
    }

    /// Whether a prepared snapshot uses this exact retention provider.
    #[must_use]
    pub fn uses_retention(&self, retention: Option<&Arc<dyn model::bytes::ByteRetention>>) -> bool {
        match (self.retention.as_ref(), retention) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    /// Prepare exact snapshot versions without changing the current baseline.
    ///
    /// # Errors
    /// A retention provider cannot preserve or identify the selected bytes.
    pub fn prepare_snapshot(
        &self,
        snapshot: Vec<(String, Vec<u8>)>,
    ) -> io::Result<PreparedBaseline> {
        self.prepare_baseline(
            snapshot
                .into_iter()
                .map(|(path, bytes)| {
                    let digest = model::leaf_digest(&bytes);
                    (path, (bytes, digest))
                })
                .collect(),
        )
    }

    /// Prepare versions whose digests the caller already verified.
    ///
    /// # Errors
    /// A retention provider fails or returns a different identity.
    pub fn prepare_baseline(&self, baseline: BaselineBytes) -> io::Result<PreparedBaseline> {
        let mut prepared = BTreeMap::new();
        for (path, (bytes, digest)) in baseline {
            let identity = model::bytes::ByteIdentity {
                digest,
                len: bytes.len() as u64,
            };
            let body = match &self.retention {
                None => BaselineBody::Memory(model::bytes::SharedBytes::from(bytes)),
                Some(retention) => {
                    let source = retention.retain(bytes)?;
                    if source.identity() != identity {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "retention returned a different baseline identity",
                        ));
                    }
                    BaselineBody::Retained(source)
                }
            };
            prepared.insert(path, BaselineEntry { identity, body });
        }
        Ok(PreparedBaseline(prepared))
    }

    /// Publish a complete prepared baseline. Release the returned old versions
    /// after the host has published its ring/root/scope state too.
    pub fn replace(&mut self, prepared: PreparedBaseline) -> PreparedBaseline {
        self.baseline_entries_bytes = prepared.0.iter().fold(0usize, |bytes, (path, entry)| {
            bytes.saturating_add(entry_heap(path.capacity(), entry))
        });
        PreparedBaseline(self.baseline.replace(prepared.0).unwrap_or_default())
    }

    /// Publish exactly the prepared movers. No-op until primed. Old versions
    /// are returned for release after the host's whole transition is published.
    pub fn advance(&mut self, prepared: PreparedBaseline, removals: &[String]) -> PreparedBaseline {
        let Some(baseline) = self.baseline.as_mut() else {
            return prepared;
        };
        let mut retired = BTreeMap::new();
        for path in removals {
            if let Some((old_path, old)) = baseline.remove_entry(path) {
                self.baseline_entries_bytes = self
                    .baseline_entries_bytes
                    .saturating_sub(entry_heap(old_path.capacity(), &old));
                retired.insert(old_path, old);
            }
        }
        for (path, entry) in prepared.0 {
            if let Some((old_path, old)) = baseline.remove_entry(&path) {
                self.baseline_entries_bytes = self
                    .baseline_entries_bytes
                    .saturating_sub(entry_heap(old_path.capacity(), &old));
                retired.insert(old_path, old);
            }
            self.baseline_entries_bytes = self
                .baseline_entries_bytes
                .saturating_add(entry_heap(path.capacity(), &entry));
            baseline.insert(path, entry);
        }
        PreparedBaseline(retired)
    }

    /// Remove any baseline entries excluded by `domain`, returning both the
    /// removed paths and their retired handles (to drop off lock).
    pub fn retain_domain(&mut self, domain: &domain::Domain) -> (Vec<String>, PreparedBaseline) {
        let Some(baseline) = self.baseline.as_mut() else {
            return (Vec::new(), PreparedBaseline::default());
        };
        let removed: Vec<String> = baseline
            .keys()
            .filter(|path| !domain.contains(Path::new(path.as_str())))
            .cloned()
            .collect();
        let mut retired = BTreeMap::new();
        for path in &removed {
            if let Some(old) = baseline.remove(path) {
                retired.insert(path.clone(), old);
            }
        }
        (removed, PreparedBaseline(retired))
    }

    /// Lease a retained baseline body; absence means absent membership only.
    ///
    /// # Errors
    /// Required backing or admission fails, or the loaded identity disagrees.
    pub fn baseline_bytes(
        &self,
        path: &str,
    ) -> io::Result<Option<Box<dyn model::bytes::ByteLease>>> {
        self.baseline
            .as_ref()
            .and_then(|baseline| baseline.get(path))
            .map(BaselineEntry::pin)
            .transpose()
    }

    /// Clone only the lightweight baseline entry handles (`Arc` / `SharedBytes`)
    /// for the named paths — zero disk I/O and zero body copies — so a caller
    /// can drop the watcher lock before pinning baseline bytes from disk.
    pub fn clone_entries<'a>(&self, paths: impl Iterator<Item = &'a str>) -> PreparedBaseline {
        let Some(baseline) = self.baseline.as_ref() else {
            return PreparedBaseline::default();
        };
        let mut cloned = BTreeMap::new();
        for path in paths {
            if let Some(entry) = baseline.get(path) {
                cloned.insert(path.to_owned(), entry.clone());
            }
        }
        PreparedBaseline(cloned)
    }

    /// Whether a baseline has been primed into this watcher.
    #[must_use]
    pub fn is_primed(&self) -> bool {
        self.baseline.is_some()
    }

    /// The digest of a baseline member's retained body, without reading it.
    #[must_use]
    pub fn entry_leaf(&self, path: &str) -> Option<[u8; 32]> {
        self.baseline
            .as_ref()
            .and_then(|baseline| baseline.get(path))
            .map(|entry| entry.identity.digest)
    }

    /// The byte length of a baseline member's retained body, without pinning or
    /// reading backing bytes from disk.
    #[must_use]
    pub fn entry_len(&self, path: &str) -> Option<u64> {
        self.baseline
            .as_ref()
            .and_then(|baseline| baseline.get(path))
            .map(|entry| entry.identity.len)
    }

    /// Borrow this watcher's retention provider, if configured.
    #[must_use]
    pub fn retention(&self) -> Option<&Arc<dyn model::bytes::ByteRetention>> {
        self.retention.as_ref()
    }

    /// Diff a CURRENT leaf view (the resident memo's, String-spelled) against
    /// the baseline at digest grain. `None` until primed. The caller supplies
    /// only UTF-8-spellable members — the same floor the byte snapshot always
    /// had (`domain_snapshot` drops non-UTF-8 NAMES from `files` while their
    /// leaves keep folding).
    #[must_use]
    pub fn diff_leaves(&self, leaves: &BTreeMap<String, [u8; 32]>) -> Option<LeafDiff> {
        self.baseline
            .as_ref()
            .map(|baseline| diff_baseline_entries(baseline, leaves))
    }

    /// [`Self::diff_leaves`] over the paths `moved` names alone: each with
    /// its leaf now, `None` for a path that is no longer a member. The same
    /// diff when every path whose leaf differs from the baseline is named; a
    /// named path that did not move adds nothing. O(paths named). `None`
    /// until primed.
    #[must_use]
    pub fn diff_moved(&self, moved: &BTreeMap<String, Option<[u8; 32]>>) -> Option<LeafDiff> {
        let baseline = self.baseline.as_ref()?;
        let mut diff = LeafDiff::default();
        for (path, now) in moved {
            match (baseline.get(path), now) {
                (Some(_), None) => diff.removed.push(path.clone()),
                (None, Some(_)) => diff.added.push(path.clone()),
                (Some(entry), Some(fresh)) if *fresh != entry.identity.digest => {
                    diff.changed.push(path.clone());
                }
                _ => {}
            }
        }
        Some(diff)
    }

    /// Classify a snapshot against the retained baseline. `None` until primed.
    /// Unchanged identities need no body read.
    ///
    /// # Errors
    /// A required before version cannot be read and verified. Nothing changes.
    pub fn classify(&self, snapshot: &[(String, Vec<u8>)]) -> io::Result<Option<WatchChanges>> {
        let Some(baseline) = self.baseline.as_ref() else {
            return Ok(None);
        };
        let disk: BTreeMap<&str, &[u8]> = snapshot
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let mut changes = WatchChanges::default();
        for (path, entry) in baseline {
            match disk.get(path.as_str()) {
                None => changes
                    .removed
                    .push((path.clone(), entry.pin()?.bytes().to_vec())),
                Some(after)
                    if after.len() as u64 != entry.identity.len
                        || model::leaf_digest(after) != entry.identity.digest =>
                {
                    changes.modified.push((
                        path.clone(),
                        entry.pin()?.bytes().to_vec(),
                        after.to_vec(),
                    ));
                }
                Some(_) => {}
            }
        }
        for (path, bytes) in snapshot {
            if !baseline.contains_key(path) {
                changes.added.push((path.clone(), bytes.clone()));
            }
        }
        Ok(Some(changes))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SetMember, SetPayload, StagedCommit, StagedCreate, StagedReplace, TEMP_SEQ, USER_RULES_DIR,
        WorkspaceRoot, apply_batch, apply_set, is_write_conflict, stage_batch, stage_create,
        stage_replace, stage_set, temp_path_for, user_rule_pages, walk,
    };
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    // Frozen §0.3 S0 content bytes (the worked fixture). The edit under test is
    // E3's: Q3 "ship by August" → "ship by September".
    const PLAN_S0: &str = "---\ntitle: Plan\n---\n# Goals\n\nShip the contract.\n\n## Q3\n\nship by August\n\n## Q4\n\n- item one\n- see [[2026-07-18]]\n- blocked on [[roadmap]]\n";
    // A small receipt file the append lands into (its own bytes are not
    // contract-pinned — this unit tests the commit mechanics, not §6.3 rendering,
    // which is RC4's gate).
    const RECEIPT_OLD: &str = "# Receipts\n";
    const RECEIPT_LINE: &str = "- splice notes/plan.md edits=1 Goals>Q3 match ^r-000099\n";
    const RECEIPT_ANCHOR: &str = "r-000099";

    fn content_rel() -> PathBuf {
        PathBuf::from("notes/plan.md")
    }
    fn receipt_rel() -> PathBuf {
        PathBuf::from("receipts/log.md")
    }

    /// A temp workspace holding the content + receipt files at known bytes.
    fn workspace() -> (tempfile::TempDir, WorkspaceRoot) {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        fs::create_dir_all(dir.path().join("receipts")).unwrap();
        fs::write(dir.path().join(content_rel()), PLAN_S0).unwrap();
        fs::write(dir.path().join(receipt_rel()), RECEIPT_OLD).unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        (dir, root)
    }

    fn q3_september() -> model::Edit {
        model::Edit {
            target: model::Ref::Hpath(vec![
                model::HpathSeg {
                    h: "Goals".into(),
                    n: None,
                },
                model::HpathSeg {
                    h: "Q3".into(),
                    n: None,
                },
            ]),
            edit: model::EditKind::Match {
                old: "ship by August".into(),
                new: "ship by September".into(),
            },
            if_node_rev: None,
        }
    }

    fn receipt_append() -> model::ReceiptAppend {
        model::ReceiptAppend {
            span: RECEIPT_OLD.len()..RECEIPT_OLD.len(), // EOF append
            text: RECEIPT_LINE.to_string(),
        }
    }

    /// Obtain a sealed `ValidatedBatch` — the only way is through `model`'s
    /// `validate_batch`.
    fn validated(receipt: Option<model::ReceiptAppend>) -> model::ValidatedBatch {
        let doc = model::build(PLAN_S0.to_string(), syntax::parse(PLAN_S0));
        let req = model::SpliceRequest {
            if_root: None,
            edits: vec![q3_september()],
            engine: None,
        };
        match model::validate_batch(&doc, None, &req, receipt) {
            model::SpliceVerdict::Validated(vb) => vb,
            other => panic!("fixture batch must validate, got {other:?}"),
        }
    }

    /// The sealed candidate the byte-landing primitives demand, for this
    /// fixture's batch over `PLAN_S0`.
    fn candidate(vb: &model::ValidatedBatch) -> model::CandidateDocument {
        model::candidate_of_batch("notes/plan.md", vb)
    }

    /// The receipt lint (§6.5 recovery): does the receipt file record the anchor
    /// a committed batch should have written? A test helper only — `fs` never
    /// interprets content (crate charter), and §6.4 puts the production lint in
    /// the policy/Go layer.
    fn receipt_recorded(receipt_bytes: &[u8], anchor: &str) -> bool {
        let needle = format!("^{anchor}");
        std::str::from_utf8(receipt_bytes).is_ok_and(|s| s.contains(&needle))
    }

    /// Cold rebuild: walk the workspace and re-derive the merkle root purely from
    /// on-disk bytes — the §6.5 recovery path (memory is disposable, disk is
    /// truth). Staged `.tmp` files are non-`.md`, so `walk` never sees them.
    fn cold_root(root: &WorkspaceRoot) -> model::MerkleRoot {
        let files: Vec<(String, Vec<u8>)> = walk(root)
            .unwrap()
            .iter()
            .map(|rel| {
                let bytes = fs::read(root.0.join(rel)).unwrap();
                (rel.to_string_lossy().replace('\\', "/"), bytes)
            })
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        model::merkle_root(&refs, 0)
    }

    fn any_tmp_in(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    }

    // ── the set commit (§4.4 set form) ──────────────────────────────────────

    /// Shared pre-image for every set-fixture content file.
    const SET_S0: &str = "# Goals\n\nship by August\n";

    fn set_edit(new_text: &str) -> model::Edit {
        model::Edit {
            target: model::Ref::Hpath(vec![model::HpathSeg {
                h: "Goals".into(),
                n: None,
            }]),
            edit: model::EditKind::Match {
                old: "ship by August".into(),
                new: new_text.into(),
            },
            if_node_rev: None,
        }
    }

    /// A sealed one-edit batch over [`SET_S0`], receipt-less (set-level receipt).
    fn set_validated(new_text: &str) -> model::ValidatedBatch {
        let doc = model::build(SET_S0.to_string(), syntax::parse(SET_S0));
        let req = model::SpliceRequest {
            if_root: None,
            edits: vec![set_edit(new_text)],
            engine: None,
        };
        match model::validate_batch(&doc, None, &req, None) {
            model::SpliceVerdict::Validated(vb) => vb,
            other => panic!("set fixture batch must validate, got {other:?}"),
        }
    }

    /// Three content files in three separate directories (so a permission
    /// sabotage hits ONE member's rename) plus the receipt file.
    fn set_workspace() -> (tempfile::TempDir, WorkspaceRoot, Vec<PathBuf>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let rels: Vec<PathBuf> = (1..=3)
            .map(|i| PathBuf::from(format!("notes/d{i}/f{i}.md")))
            .collect();
        for rel in &rels {
            fs::create_dir_all(dir.path().join(rel.parent().unwrap())).unwrap();
            fs::write(dir.path().join(rel), SET_S0).unwrap();
        }
        fs::create_dir_all(dir.path().join("receipts")).unwrap();
        fs::write(dir.path().join(receipt_rel()), RECEIPT_OLD).unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        (dir, root, rels)
    }

    /// `(batch, candidate)` per member — owned so members can borrow them.
    fn set_batches(rels: &[PathBuf]) -> Vec<(model::ValidatedBatch, model::CandidateDocument)> {
        rels.iter()
            .enumerate()
            .map(|(i, rel)| {
                let vb = set_validated(&format!("ship by September-{}", i + 1));
                let cand = model::candidate_of_batch(&rel.to_string_lossy(), &vb);
                (vb, cand)
            })
            .collect()
    }

    fn set_members<'a>(
        rels: &'a [PathBuf],
        owned: &'a [(model::ValidatedBatch, model::CandidateDocument)],
    ) -> Vec<SetMember<'a>> {
        rels.iter()
            .zip(owned)
            .map(|(rel, (vb, cand))| SetMember {
                content_path: rel,
                payload: SetPayload::Edit {
                    batch: vb,
                    expected_content: SET_S0.as_bytes(),
                    candidate: cand,
                },
            })
            .collect()
    }

    /// SET GATE 1: an N-file set plus receipt lands whole — every member holds
    /// its new bytes, the receipt appended, no staged litter anywhere.
    #[test]
    fn set_commit_lands_every_member_receipt_last() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let append = receipt_append();

        apply_set(&root, &members, Some((&receipt_rel(), &append))).expect("the set lands whole");

        for (i, rel) in rels.iter().enumerate() {
            assert_eq!(
                fs::read(dir.path().join(rel)).unwrap(),
                SET_S0
                    .replace("ship by August", &format!("ship by September-{}", i + 1))
                    .as_bytes(),
                "member {} holds its new bytes",
                i + 1
            );
            assert!(
                !any_tmp_in(&dir.path().join(rel.parent().unwrap())),
                "no staged litter beside member {}",
                i + 1
            );
        }
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            format!("{RECEIPT_OLD}{RECEIPT_LINE}").as_bytes(),
            "receipt appended (last rename)"
        );
    }

    /// SET GATE 2 (validate-all-then-apply): pre-image drift on ANY member
    /// refuses the WHOLE set with the typed write-conflict — no member's bytes
    /// move, no staged litter survives.
    #[test]
    fn set_verify_drift_refuses_whole_nothing_landed() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let append = receipt_append();

        let staged = stage_set(&root, &members, Some((&receipt_rel(), &append))).unwrap();
        // Out-of-band writer moves member 2 between stage and commit.
        let drifted = "# Goals\n\nship by NEVER\n";
        fs::write(dir.path().join(&rels[1]), drifted).unwrap();

        let err = staged.commit().expect_err("drift refuses the whole set");
        assert!(is_write_conflict(&err), "typed write-conflict, got {err:?}");
        assert_eq!(
            fs::read(dir.path().join(&rels[0])).unwrap(),
            SET_S0.as_bytes(),
            "member 1 untouched — nothing landed"
        );
        assert_eq!(
            fs::read(dir.path().join(&rels[1])).unwrap(),
            drifted.as_bytes(),
            "the out-of-band bytes stand (never clobbered)"
        );
        assert_eq!(
            fs::read(dir.path().join(&rels[2])).unwrap(),
            SET_S0.as_bytes(),
            "member 3 untouched — nothing landed"
        );
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            RECEIPT_OLD.as_bytes(),
            "receipt untouched"
        );
        for rel in &rels {
            assert!(
                !any_tmp_in(&dir.path().join(rel.parent().unwrap())),
                "refusal leaves no staged litter"
            );
        }
    }

    /// SET GATE 3 (in-memory rollback, no journal — ruling 2026-08-14): a
    /// rename FAILURE mid-sequence restores every already-renamed member to
    /// its pre-image, and the error names the failing member.
    #[test]
    #[cfg(unix)]
    fn set_rename_failure_rolls_back_previous_renames() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);

        let staged = stage_set(&root, &members, None).unwrap();
        // Member 3's parent goes read-only AFTER staging: verify still reads,
        // the rename fails EACCES — members 1 and 2 have already renamed.
        let locked = dir.path().join(rels[2].parent().unwrap());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

        let err = staged.commit().expect_err("member 3's rename fails");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let msg = err.to_string();
        assert!(
            msg.contains("f3.md") && msg.contains("Rolled back"),
            "error names the failing member and the rollback: {msg}"
        );
        for (i, rel) in rels.iter().enumerate() {
            assert_eq!(
                fs::read(dir.path().join(rel)).unwrap(),
                SET_S0.as_bytes(),
                "member {} back at its pre-image (in-memory rollback)",
                i + 1
            );
        }
    }

    /// SET GATE 4 (receipt-rename-last is load-bearing): a receipt rename
    /// failure restores ALL content members — in every reachable non-crash
    /// state, a resolvable receipt anchor implies the whole set landed (§6.6).
    #[test]
    #[cfg(unix)]
    fn set_receipt_rename_failure_restores_all_members() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let append = receipt_append();

        let staged = stage_set(&root, &members, Some((&receipt_rel(), &append))).unwrap();
        let locked = dir.path().join("receipts");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

        let err = staged.commit().expect_err("the receipt rename fails");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            err.to_string().contains("receipt rename"),
            "error names the receipt step: {err}"
        );
        for (i, rel) in rels.iter().enumerate() {
            assert_eq!(
                fs::read(dir.path().join(rel)).unwrap(),
                SET_S0.as_bytes(),
                "member {} restored — no content landed without its receipt",
                i + 1
            );
        }
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            RECEIPT_OLD.as_bytes(),
            "receipt file untouched"
        );
    }

    const OUTSIDE: &str = "# Goals\n\nsaved by another writer\n";

    /// Another writer saves a member after the set's first rename and before
    /// that member's own: the save stands, the set refuses, and the member
    /// already renamed is back at its pre-image.
    #[test]
    fn set_commit_keeps_a_save_made_between_its_renames() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let second = dir.path().join(&rels[1]);

        let result = stage_set(&root, &members, None)
            .unwrap()
            .commit_stepped(|step| {
                if step == 1 {
                    fs::write(&second, OUTSIDE).unwrap();
                }
            });

        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            OUTSIDE,
            "the other writer's save stands"
        );
        let err = result.expect_err("a member that moved refuses the set");
        assert!(is_write_conflict(&err), "typed write-conflict, got {err:?}");
        for rel in [&rels[0], &rels[2]] {
            assert_eq!(
                fs::read_to_string(dir.path().join(rel)).unwrap(),
                SET_S0,
                "{} holds its pre-image",
                rel.display()
            );
        }
        for rel in &rels {
            assert!(
                !any_tmp_in(&dir.path().join(rel.parent().unwrap())),
                "refusal leaves no staged litter"
            );
        }
    }

    /// Another writer creates a birth's path after the set's first rename: the
    /// new file stands and the set refuses.
    #[test]
    fn set_commit_keeps_a_file_created_at_a_birth_between_its_renames() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let mut members = set_members(&rels[..2], &owned[..2]);
        let born = PathBuf::from("notes/d3/born.md");
        members[1] = SetMember {
            content_path: &born,
            payload: SetPayload::Birth {
                candidate: &owned[1].1,
            },
        };
        let born_abs = dir.path().join(&born);

        let result = stage_set(&root, &members, None)
            .unwrap()
            .commit_stepped(|step| {
                if step == 1 {
                    fs::write(&born_abs, OUTSIDE).unwrap();
                }
            });

        assert_eq!(
            fs::read_to_string(&born_abs).unwrap(),
            OUTSIDE,
            "the other writer's file stands"
        );
        let err = result.expect_err("an occupied birth refuses the set");
        assert!(is_write_conflict(&err), "typed write-conflict, got {err:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join(&rels[0])).unwrap(),
            SET_S0,
            "the edited member holds its pre-image"
        );
    }

    /// Another writer appends to the receipt file while the members rename:
    /// its line stands, the set refuses, every member is back.
    #[test]
    fn set_commit_keeps_a_receipt_line_appended_between_its_renames() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let append = receipt_append();
        let receipt = dir.path().join(receipt_rel());
        let appended = format!("{RECEIPT_OLD}another writer's line\n");

        let result = stage_set(&root, &members, Some((&receipt_rel(), &append)))
            .unwrap()
            .commit_stepped(|step| {
                if step == rels.len() {
                    fs::write(&receipt, &appended).unwrap();
                }
            });

        assert_eq!(
            fs::read_to_string(&receipt).unwrap(),
            appended,
            "the other writer's line stands"
        );
        let err = result.expect_err("a receipt file that moved refuses the set");
        assert!(is_write_conflict(&err), "typed write-conflict, got {err:?}");
        for rel in &rels {
            assert_eq!(
                fs::read_to_string(dir.path().join(rel)).unwrap(),
                SET_S0,
                "{} holds its pre-image",
                rel.display()
            );
        }
    }

    /// Another writer saves two members the set has already renamed, an edit
    /// and a birth, and a later rename then fails: the rollback writes over
    /// neither save, restores the rest, and the error names both.
    #[test]
    fn set_rollback_keeps_a_save_made_on_a_renamed_member() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let mut members = set_members(&rels, &owned);
        let born = PathBuf::from("notes/d1/born.md");
        members.insert(
            0,
            SetMember {
                content_path: &born,
                payload: SetPayload::Birth {
                    candidate: &owned[0].1,
                },
            },
        );
        let staged = stage_set(&root, &members, None).unwrap();
        let last_tmp = staged.contents[3].file.tmp.clone();
        let saved = [dir.path().join(&born), dir.path().join(&rels[0])];

        let err = staged
            .commit_stepped(|step| {
                if step == 3 {
                    for path in &saved {
                        fs::write(path, OUTSIDE).unwrap();
                    }
                    fs::remove_file(&last_tmp).unwrap();
                }
            })
            .expect_err("the last rename has no temp to rename");

        for path in &saved {
            assert_eq!(
                fs::read_to_string(path).ok().as_deref(),
                Some(OUTSIDE),
                "the save on {} stands",
                path.display()
            );
        }
        for rel in &rels[1..] {
            assert_eq!(
                fs::read_to_string(dir.path().join(rel)).unwrap(),
                SET_S0,
                "{} holds its pre-image",
                rel.display()
            );
        }
        let msg = err.to_string();
        assert!(
            msg.contains("Left as another writer saved them")
                && msg.contains("born.md")
                && msg.contains("f1.md"),
            "the error names the files it left: {msg}"
        );
    }

    /// `notes/plan.md` staged with its receipt line, one file a rule edits and
    /// two it creates: the steps are plan, edited, first birth, second birth,
    /// receipt.
    fn staged_with_rules(
        dir: &Path,
        root: &WorkspaceRoot,
        edited: &Path,
        births: [&Path; 2],
    ) -> (StagedCommit, Vec<StagedReplace>, Vec<StagedCreate>) {
        fs::write(dir.join(content_rel()), PLAN_S0).unwrap();
        let vb = validated(Some(receipt_append()));
        let plan = stage_batch(
            root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();
        let text = model::candidate_of_batch("rule.md", &set_validated("set by a rule"));
        let replace = stage_replace(root, edited, SET_S0.as_bytes(), &text).unwrap();
        let creates = births.map(|rel| stage_create(root, rel, &text).unwrap());
        (plan, vec![replace], creates.into())
    }

    /// Another writer saves one file of the write after it was renamed, and a
    /// later birth then finds its path taken: the save stands, whichever file
    /// it is on, and every other file is back at its pre-image.
    #[test]
    fn a_write_with_rule_files_rolls_back_over_no_save() {
        for saved in 0..3 {
            let (dir, root, rels) = set_workspace();
            let births = [Path::new("notes/d2/a.md"), Path::new("notes/d3/b.md")];
            let (plan, replaces, creates) = staged_with_rules(dir.path(), &root, &rels[0], births);
            let files = [content_rel(), rels[0].clone(), births[0].to_path_buf()];
            let taken = dir.path().join(births[1]);

            let err = plan
                .into_set(replaces, creates)
                .commit_stepped(|step| {
                    if step == 3 {
                        fs::write(dir.path().join(&files[saved]), OUTSIDE).unwrap();
                        fs::write(&taken, OUTSIDE).unwrap();
                    }
                })
                .expect_err("a taken birth refuses the write");

            for (i, pre_image) in [Some(PLAN_S0), Some(SET_S0), None].into_iter().enumerate() {
                let want = if i == saved { Some(OUTSIDE) } else { pre_image };
                assert_eq!(
                    fs::read_to_string(dir.path().join(&files[i]))
                        .ok()
                        .as_deref(),
                    want,
                    "{} after a save on {}",
                    files[i].display(),
                    files[saved].display()
                );
            }
            assert_eq!(fs::read_to_string(&taken).unwrap(), OUTSIDE);
            assert_eq!(
                fs::read_to_string(dir.path().join(receipt_rel())).unwrap(),
                RECEIPT_OLD
            );
            assert!(
                !is_write_conflict(&err),
                "left-to-other-writer rollback must not advise refresh/retry, got {err:?}"
            );
            assert!(
                err.to_string()
                    .contains("Left as another writer saved them"),
                "error names the left file: {err}"
            );
        }
    }

    /// Round 5 Row 8: when rollback leaves an already-renamed member as
    /// another writer saved it (`restore.left` non-empty), returning typed
    /// `WriteConflict` tells the caller `recovery: refresh` ("re-read and
    /// retry") on the failing member alone, risking a double-apply on the left
    /// file whose text may already hold this set's edit.
    #[test]
    fn rollback_leaving_saved_member_does_not_emit_refresh_re_read_and_retry() {
        let (dir, root, rels) = set_workspace();
        let births = [Path::new("notes/d2/a.md"), Path::new("notes/d3/b.md")];
        let (plan, replaces, creates) = staged_with_rules(dir.path(), &root, &rels[0], births);
        let err = plan
            .into_set(replaces, creates)
            .commit_stepped(|step| {
                if step == 3 {
                    fs::write(dir.path().join(content_rel()), OUTSIDE).unwrap();
                    fs::write(dir.path().join(births[1]), OUTSIDE).unwrap();
                }
            })
            .expect_err("taken birth refuses");
        assert!(
            !is_write_conflict(&err),
            "partial-persistence rollback (left non-empty) must not map to refresh/re-read-and-retry: {err}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("Left as another writer saved them") && !msg.contains("re-read and retry"),
            "error must name left file and not instruct blind retry: {msg}"
        );
    }

    /// Another writer appends to the receipt file after the content rename,
    /// for a plain write and for one with rule files: the line stands, the
    /// write refuses, and every file is back.
    #[test]
    fn a_write_keeps_a_receipt_line_appended_after_its_content_rename() {
        for with_rules in [false, true] {
            let (dir, root, rels) = set_workspace();
            let births = [Path::new("notes/d2/a.md"), Path::new("notes/d3/b.md")];
            let (plan, mut replaces, mut creates) =
                staged_with_rules(dir.path(), &root, &rels[0], births);
            if !with_rules {
                replaces.clear();
                creates.clear();
            }
            let last = 1 + replaces.len() + creates.len();
            let receipt = dir.path().join(receipt_rel());
            let appended = format!("{RECEIPT_OLD}another writer's line\n");

            let result = plan.into_set(replaces, creates).commit_stepped(|step| {
                if step == last {
                    fs::write(&receipt, &appended).unwrap();
                }
            });

            assert_eq!(
                fs::read_to_string(&receipt).unwrap(),
                appended,
                "the other writer's line stands, rules: {with_rules}"
            );
            let err = result.expect_err("a receipt file that moved refuses the write");
            assert!(is_write_conflict(&err), "typed write-conflict, got {err:?}");
            assert_eq!(
                fs::read_to_string(dir.path().join(content_rel())).unwrap(),
                PLAN_S0
            );
            assert_eq!(
                fs::read_to_string(dir.path().join(&rels[0])).unwrap(),
                SET_S0
            );
            for rel in births {
                assert!(!dir.path().join(rel).exists(), "{} is gone", rel.display());
            }
        }
    }

    #[test]
    fn from_staged_rolls_back_on_mid_rename_outside_edit() {
        use crate::{StagedEntry, StagedSet, write_conflict_path};

        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(tmp.path().to_path_buf());
        fs::write(root.0.join("a.md"), b"# A\n\nbefore\n").unwrap();
        fs::write(root.0.join("b.md"), b"# B\n\nbefore\n").unwrap();

        let a_after = model::candidate_of_body("a.md", "# A\n\nafter\n".to_string());
        let b_after = model::candidate_of_body("b.md", "# B\n\nafter\n".to_string());
        let c_after = model::candidate_of_body("c.md", "# C\n\nborn\n".to_string());
        let staged_a =
            stage_replace(&root, Path::new("a.md"), b"# A\n\nbefore\n", &a_after).expect("stage a");
        let staged_c = stage_create(&root, Path::new("c.md"), &c_after).expect("stage c");
        let staged_b =
            stage_replace(&root, Path::new("b.md"), b"# B\n\nbefore\n", &b_after).expect("stage b");

        let set = StagedSet::from_staged(vec![
            StagedEntry::Replace(staged_a),
            StagedEntry::Create(staged_c),
            StagedEntry::Replace(staged_b),
        ]);
        let b_path = root.0.join("b.md");
        let err = set
            .commit_stepped(|step| {
                // After member 0 (a.md) and member 1 (c.md) have renamed, an
                // outside writer saves b.md right before member 2 renames.
                if step == 2 {
                    fs::write(&b_path, "# B\n\noutside save\n").expect("outside");
                }
            })
            .expect_err("mid-rename outside save must refuse write_conflict");

        assert!(is_write_conflict(&err), "{err}");
        assert_eq!(write_conflict_path(&err), Some(b_path.as_path()));
        assert_eq!(
            fs::read_to_string(root.0.join("a.md")).unwrap(),
            "# A\n\nbefore\n",
            "member 0 rolled back to its pre-image"
        );
        assert!(
            !root.0.join("c.md").exists(),
            "member 1 birth removed on rollback"
        );
        assert_eq!(
            fs::read_to_string(&b_path).unwrap(),
            "# B\n\noutside save\n",
            "outside save on member 2 preserved"
        );
    }

    #[test]
    fn active_set_commits_tracks_in_flight_staged_set_renames() {
        use crate::{StagedEntry, StagedSet, active_set_commits};

        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(tmp.path().to_path_buf());
        fs::write(root.0.join("a.md"), b"# A\n\nbefore\n").unwrap();
        fs::write(root.0.join("b.md"), b"# B\n\nbefore\n").unwrap();

        let a_after = model::candidate_of_body("a.md", "# A\n\nafter\n".to_string());
        let b_after = model::candidate_of_body("b.md", "# B\n\nafter\n".to_string());
        let staged_a =
            stage_replace(&root, Path::new("a.md"), b"# A\n\nbefore\n", &a_after).expect("stage a");
        let staged_b =
            stage_replace(&root, Path::new("b.md"), b"# B\n\nbefore\n", &b_after).expect("stage b");

        let mut seen_during_renames = false;
        StagedSet::from_staged(vec![
            StagedEntry::Replace(staged_a),
            StagedEntry::Replace(staged_b),
        ])
        .commit_stepped(|step| {
            if step == 1 {
                seen_during_renames = active_set_commits() >= 1;
            }
        })
        .expect("commit");
        assert!(
            seen_during_renames,
            "active_set_commits must be > 0 between rename 0 and rename 1"
        );
    }

    /// Run `body` with `honest_sync_path` failing `fail` calls after letting
    /// `skip` calls pass on this thread, restoring the slot even on panic.
    fn with_failing_dir_sync<T>(skip: usize, fail: usize, body: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                super::INJECT_SYNC_PATH_ERR.with(|cell| cell.set(None));
            }
        }
        let _reset = Reset;
        super::INJECT_SYNC_PATH_ERR.with(|cell| cell.set(Some((skip, fail))));
        body()
    }

    /// `docs/laws.md` (the fsync class): a failed parent-directory fsync after
    /// a visible rename never turns a committed plain write into a reported
    /// failure (nor a false "nothing landed" rollback message while the new
    /// bytes sit on disk).
    #[test]
    fn plain_commit_succeeds_when_parent_dir_fsync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        fs::write(dir.path().join(content_rel()), PLAN_S0).unwrap();

        let vb = validated(None);
        let cand = candidate(&vb);
        let expected_after = cand.raw().to_owned();
        let staged =
            stage_batch(&root, &content_rel(), None, &vb, PLAN_S0.as_bytes(), &cand).unwrap();

        let res = with_failing_dir_sync(0, 1, || staged.commit());
        assert!(
            res.is_ok(),
            "parent dir fsync after visible rename must not fail commit: {res:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(content_rel())).unwrap(),
            expected_after
        );
    }

    /// `docs/laws.md` (the fsync class): in a multi-member set, a failed
    /// parent-directory fsync after a member's rename never triggers a
    /// rollback of earlier members while leaving the already-renamed member
    /// with its new bytes on disk.
    #[test]
    fn set_commit_succeeds_when_parent_dir_fsync_fails() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let members = set_members(&rels[..2], &owned[..2]);
        let want0 = owned[0].1.raw().to_owned();
        let want1 = owned[1].1.raw().to_owned();
        let staged = stage_set(&root, &members, None).unwrap();

        // Fail the deduplicated parent-dir fsync after both members rename.
        let outcome = with_failing_dir_sync(0, 1, || staged.commit());
        assert!(
            outcome.is_ok(),
            "parent dir fsync after visible rename must not fail or roll back set: {outcome:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(&rels[0])).unwrap(),
            want0
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(&rels[1])).unwrap(),
            want1
        );
    }

    /// `docs/laws.md` (the fsync class): a failed parent-directory fsync after
    /// `remove_file` unlinked the file never reports the deletion as failed.
    #[test]
    fn remove_file_succeeds_when_parent_dir_fsync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        fs::write(dir.path().join(content_rel()), PLAN_S0).unwrap();

        let res = with_failing_dir_sync(0, 1, || super::remove_file(&root, &content_rel()));
        assert!(
            res.is_ok(),
            "parent dir fsync after visible unlink must not fail remove_file: {res:?}"
        );
        assert!(!dir.path().join(content_rel()).exists());
    }

    /// PR 558 review row 7: `StagedSet::commit` must deduplicate parent
    /// directory fsyncs across all renamed members and the receipt instead of
    /// issuing one `fsync_dir` per member.
    #[test]
    fn staged_set_commit_deduplicates_parent_dir_fsyncs() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        fs::create_dir_all(dir.path().join("other")).unwrap();

        let mut rels = Vec::new();
        for i in 0..4 {
            let rel = PathBuf::from(format!("notes/m{i}.md"));
            fs::write(dir.path().join(&rel), SET_S0).unwrap();
            rels.push(rel);
        }
        for i in 0..2 {
            let rel = PathBuf::from(format!("other/m{i}.md"));
            fs::write(dir.path().join(&rel), SET_S0).unwrap();
            rels.push(rel);
        }
        let receipt_rel = PathBuf::from("notes/receipt.md");
        fs::write(dir.path().join(&receipt_rel), "# Log\n").unwrap();

        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let append = model::ReceiptAppend {
            span: model::ByteSpan { start: 6, end: 6 },
            text: "- ok\n".into(),
        };
        let staged = stage_set(&root, &members, Some((&receipt_rel, &append))).unwrap();

        let synced = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let synced_hook = std::sync::Arc::clone(&synced);
        super::with_on_fsync_dir(
            move |p| synced_hook.lock().unwrap().push(p.to_path_buf()),
            || staged.commit(),
        )
        .unwrap();

        let dirs = synced.lock().unwrap();
        assert_eq!(
            dirs.len(),
            2,
            "6 members + 1 receipt across 2 dirs must fsync each unique parent dir once, got {dirs:?}"
        );
    }

    /// PR 558 review row 7: `commit_defer_dir_sync` issues zero parent-dir
    /// fsyncs while renaming and flushes each unique parent dir once on
    /// `.flush()` (and on `Drop` if dropped unflushed).
    #[test]
    fn pending_dir_syncs_defers_until_flush_and_flushes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        let rels = vec![PathBuf::from("notes/a.md"), PathBuf::from("notes/b.md")];
        for rel in &rels {
            fs::write(dir.path().join(rel), SET_S0).unwrap();
        }
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let staged = stage_set(&root, &members, None).unwrap();

        let synced = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let synced_hook = std::sync::Arc::clone(&synced);
        super::with_on_fsync_dir(
            move |p| synced_hook.lock().unwrap().push(p.to_path_buf()),
            || {
                let pending = staged.commit_defer_dir_sync().unwrap();
                assert!(
                    synced.lock().unwrap().is_empty(),
                    "commit_defer_dir_sync must issue zero dir fsyncs before flush"
                );
                pending.flush();
                assert_eq!(
                    synced.lock().unwrap().len(),
                    1,
                    "flush must fsync the deduplicated parent dir once"
                );
            },
        );

        // Also verify dropping an unflushed PendingDirSyncs still flushes once.
        let rels2 = vec![PathBuf::from("notes/c.md"), PathBuf::from("notes/d.md")];
        for rel in &rels2 {
            fs::write(dir.path().join(rel), SET_S0).unwrap();
        }
        let owned2 = set_batches(&rels2);
        let members2 = set_members(&rels2, &owned2);
        let staged2 = stage_set(&root, &members2, None).unwrap();
        let drop_synced = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let drop_hook = std::sync::Arc::clone(&drop_synced);
        super::with_on_fsync_dir(
            move |p| drop_hook.lock().unwrap().push(p.to_path_buf()),
            || {
                let pending = staged2.commit_defer_dir_sync().unwrap();
                assert!(drop_synced.lock().unwrap().is_empty());
                drop(pending);
            },
        );
        assert_eq!(
            drop_synced.lock().unwrap().len(),
            1,
            "dropping unflushed PendingDirSyncs must still flush the unique parent dir"
        );
    }

    /// PR #651 R3 P1 (receipt ordering): `PendingDirSyncs` must flush every
    /// content parent directory BEFORE a dependent receipt directory even when
    /// the receipt directory sorts lexicographically earlier (`a_receipts` <
    /// `z_notes`) or also held an earlier content member.
    #[test]
    fn pending_dir_syncs_flushes_prerequisites_before_dependent_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("a_receipts")).unwrap();
        fs::create_dir_all(dir.path().join("z_notes")).unwrap();
        let rels = vec![
            PathBuf::from("a_receipts/other.md"),
            PathBuf::from("z_notes/doc.md"),
        ];
        for rel in &rels {
            fs::write(dir.path().join(rel), SET_S0).unwrap();
        }
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let receipt_path = Path::new("a_receipts/log.md");
        fs::write(dir.path().join(receipt_path), RECEIPT_OLD).unwrap();
        let append = receipt_append();
        let staged = stage_set(&root, &members, Some((receipt_path, &append))).unwrap();

        let synced = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let hook_synced = std::sync::Arc::clone(&synced);
        super::with_on_fsync_dir(
            move |p| hook_synced.lock().unwrap().push(p.to_path_buf()),
            || {
                let pending = staged.commit_defer_dir_sync().unwrap();
                assert!(
                    synced.lock().unwrap().is_empty(),
                    "same-mount set+receipt dir fsyncs must stay deferred until flush()"
                );
                pending.flush();
            },
        );
        let dirs = synced.lock().unwrap();
        assert_eq!(
            dirs.as_slice(),
            &[dir.path().join("z_notes"), dir.path().join("a_receipts")],
            "prerequisite content dir z_notes must flush strictly before dependent receipt dir a_receipts"
        );
    }

    /// PR #651 R3 P1 (leading promotion G3 barrier): `commit_with_leading_defer_dir_sync`
    /// must flush the leading anchor promotion's parent directory BEFORE
    /// renaming the dependent pinning page, even when the pinning dir sorts
    /// lexicographically earlier (`a_pin` < `z_target`).
    #[test]
    fn leading_promotion_flushes_target_dir_before_pinning_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("a_pin")).unwrap();
        fs::create_dir_all(dir.path().join("z_target")).unwrap();
        fs::write(dir.path().join("a_pin/card.md"), SET_S0).unwrap();
        fs::write(dir.path().join("z_target/spec.md"), SET_S0).unwrap();

        let pin_batch = set_validated("pinned");
        let pin_cand = model::candidate_of_batch("a_pin/card.md", &pin_batch);
        let staged_pin = stage_batch(
            &root,
            Path::new("a_pin/card.md"),
            None,
            &pin_batch,
            SET_S0.as_bytes(),
            &pin_cand,
        )
        .unwrap();
        let promo_cand = model::candidate_of_batch("z_target/spec.md", &set_validated("promoted"));
        let staged_promo = stage_replace(
            &root,
            Path::new("z_target/spec.md"),
            SET_S0.as_bytes(),
            &promo_cand,
        )
        .unwrap();

        let events =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::<(&'static str, PathBuf)>::new()));
        let rename_events = std::sync::Arc::clone(&events);
        let sync_events = std::sync::Arc::clone(&events);
        super::with_on_fsync_dir(
            move |p| {
                sync_events
                    .lock()
                    .unwrap()
                    .push(("fsync_dir", p.to_path_buf()));
            },
            || {
                with_before_rename(
                    move |p| {
                        rename_events
                            .lock()
                            .unwrap()
                            .push(("rename", p.to_path_buf()));
                    },
                    || {
                        let pending = staged_pin
                            .commit_with_leading_defer_dir_sync(
                                vec![staged_promo],
                                Vec::new(),
                                Vec::new(),
                            )
                            .unwrap();
                        pending.flush();
                    },
                );
            },
        );

        let log = events.lock().unwrap();
        let target_sync = log
            .iter()
            .position(|(kind, p)| *kind == "fsync_dir" && *p == dir.path().join("z_target"))
            .expect("z_target dir must be fsync'd");
        let pin_rename = log
            .iter()
            .position(|(kind, p)| *kind == "rename" && *p == dir.path().join("a_pin/card.md"))
            .expect("a_pin/card.md must be renamed");
        let pin_sync = log
            .iter()
            .position(|(kind, p)| *kind == "fsync_dir" && *p == dir.path().join("a_pin"))
            .expect("a_pin dir must be fsync'd");
        assert!(
            target_sync < pin_rename,
            "leading promotion dir z_target must fsync BEFORE pinning page rename; log={log:?}"
        );
        assert!(
            pin_rename < pin_sync,
            "pinning page dir a_pin must fsync after its rename; log={log:?}"
        );
    }

    /// PR #678 R1 P1 (a): `StagedSet::prepend_replace` must increment
    /// `leading_count` so a standalone anchor promotion in `commit_set` fires
    /// the G3 barrier and fsyncs the promoted target dir BEFORE renaming the
    /// dependent pinning page (`a_pin` < `z_target`).
    #[test]
    fn prepend_replace_flushes_leading_promotion_dir_before_pinning_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("a_pin")).unwrap();
        fs::create_dir_all(dir.path().join("b_peer")).unwrap();
        fs::create_dir_all(dir.path().join("z_target")).unwrap();
        fs::write(dir.path().join("a_pin/card.md"), SET_S0).unwrap();
        fs::write(dir.path().join("b_peer/peer.md"), SET_S0).unwrap();
        fs::write(dir.path().join("z_target/spec.md"), SET_S0).unwrap();

        let rels = vec![
            PathBuf::from("a_pin/card.md"),
            PathBuf::from("b_peer/peer.md"),
        ];
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let mut staged = stage_set(&root, &members, None).unwrap();

        let promo_cand = model::candidate_of_batch("z_target/spec.md", &set_validated("promoted"));
        let staged_promo = stage_replace(
            &root,
            Path::new("z_target/spec.md"),
            SET_S0.as_bytes(),
            &promo_cand,
        )
        .unwrap();
        staged.prepend_replace(staged_promo);

        let events =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::<(&'static str, PathBuf)>::new()));
        let rename_events = std::sync::Arc::clone(&events);
        let sync_events = std::sync::Arc::clone(&events);
        super::with_on_fsync_dir(
            move |p| {
                sync_events
                    .lock()
                    .unwrap()
                    .push(("fsync_dir", p.to_path_buf()));
            },
            || {
                with_before_rename(
                    move |p| {
                        rename_events
                            .lock()
                            .unwrap()
                            .push(("rename", p.to_path_buf()));
                    },
                    || {
                        let pending = staged.commit_defer_dir_sync().unwrap();
                        pending.flush();
                    },
                );
            },
        );

        let log = events.lock().unwrap();
        let target_sync = log
            .iter()
            .position(|(kind, p)| *kind == "fsync_dir" && *p == dir.path().join("z_target"))
            .expect("z_target dir must be fsync'd");
        let pin_rename = log
            .iter()
            .position(|(kind, p)| *kind == "rename" && *p == dir.path().join("a_pin/card.md"))
            .expect("a_pin/card.md must be renamed");
        let pin_sync = log
            .iter()
            .position(|(kind, p)| *kind == "fsync_dir" && *p == dir.path().join("a_pin"))
            .expect("a_pin dir must be fsync'd");
        assert!(
            target_sync < pin_rename,
            "prepended leading promotion dir z_target must fsync BEFORE pinning page rename; log={log:?}"
        );
        assert!(
            pin_rename < pin_sync,
            "pinning page dir a_pin must fsync after its rename; log={log:?}"
        );
    }

    /// When a post-barrier member conflicts, `before_rollback` must fire
    /// strictly BEFORE `restore_renamed` runs `fsync_dir`, restoring the
    /// already-renamed leading member cleanly with zero `.tmp` litter.
    #[test]
    fn before_rollback_runs_before_restore_on_post_barrier_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("a_pin")).unwrap();
        fs::create_dir_all(dir.path().join("b_peer")).unwrap();
        fs::create_dir_all(dir.path().join("z_target")).unwrap();
        fs::write(dir.path().join("a_pin/card.md"), SET_S0).unwrap();
        fs::write(dir.path().join("b_peer/peer.md"), SET_S0).unwrap();
        fs::write(dir.path().join("z_target/spec.md"), SET_S0).unwrap();

        let rels = vec![
            PathBuf::from("a_pin/card.md"),
            PathBuf::from("b_peer/peer.md"),
        ];
        let owned = set_batches(&rels);
        let members = set_members(&rels, &owned);
        let mut staged = stage_set(&root, &members, None).unwrap();

        let promo_cand = model::candidate_of_batch("z_target/spec.md", &set_validated("promoted"));
        let staged_promo = stage_replace(
            &root,
            Path::new("z_target/spec.md"),
            SET_S0.as_bytes(),
            &promo_cand,
        )
        .unwrap();
        staged.prepend_replace(staged_promo);

        let card_path = dir.path().join("a_pin/card.md");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let sync_events = std::sync::Arc::clone(&events);
        let rollback_events = std::sync::Arc::clone(&events);
        let err = super::with_on_fsync_dir(
            move |_| sync_events.lock().unwrap().push("fsync_dir"),
            || {
                staged
                    .commit_defer_dir_sync_with_hook(|event| match event {
                        super::SetCommitEvent::Barrier(syncs) => {
                            syncs.flush();
                            // External edit lands during the barrier before a_pin/card.md renames.
                            fs::write(&card_path, "# Card\n\nexternal edit.\n").unwrap();
                        }
                        super::SetCommitEvent::BeforeRollback => {
                            rollback_events.lock().unwrap().push("before_rollback");
                        }
                    })
                    .expect_err("post-barrier drift must fail and roll back")
            },
        );
        assert!(is_write_conflict(&err), "expected write_conflict: {err}");
        let log = events.lock().unwrap();
        assert_eq!(
            log.as_slice(),
            &["fsync_dir", "before_rollback", "fsync_dir"],
            "before_rollback must fire between barrier fsync and restore fsync: {log:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("z_target/spec.md")).unwrap(),
            SET_S0,
            "z_target/spec.md must hold its pre-image after rollback"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("a_pin/card.md")).unwrap(),
            "# Card\n\nexternal edit.\n",
            "external writer's edit on a_pin/card.md must survive"
        );
        for sub in ["z_target", "a_pin", "b_peer"] {
            let tmps: Vec<_> = fs::read_dir(dir.path().join(sub))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(tmps.is_empty(), "{sub} must have no .tmp litter: {tmps:?}");
        }
    }

    /// Rollback contract Row 1 (`any_renamed` guard): when every content member
    /// in a set was unchanged (`land_without_dir_sync` returned `Ok(None)`) and
    /// receipt verification fails afterwards, nothing was renamed on disk so
    /// `SetCommitEvent::BeforeRollback` must NOT be emitted.
    #[test]
    fn unchanged_member_receipt_failure_skips_before_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(dir.path().join("a")).unwrap();
        fs::create_dir_all(dir.path().join("r")).unwrap();

        let cand1 = model::candidate_of_batch("a/one.md", &set_validated("unchanged"));
        let cand2 = model::candidate_of_batch("a/two.md", &set_validated("unchanged"));
        fs::write(dir.path().join("a/one.md"), cand1.raw()).unwrap();
        fs::write(dir.path().join("a/two.md"), cand2.raw()).unwrap();
        fs::write(dir.path().join("r/log.md"), "# Log\n").unwrap();

        let members = vec![
            SetMember {
                content_path: Path::new("a/one.md"),
                payload: SetPayload::Replace {
                    expected_content: cand1.raw().as_bytes(),
                    candidate: &cand1,
                },
            },
            SetMember {
                content_path: Path::new("a/two.md"),
                payload: SetPayload::Replace {
                    expected_content: cand2.raw().as_bytes(),
                    candidate: &cand2,
                },
            },
        ];
        let append = model::ReceiptAppend {
            span: model::ByteSpan { start: 6, end: 6 },
            text: "- r-1\n".into(),
        };
        let staged = super::stage_set_expected(
            &root,
            &members,
            Some((Path::new("r/log.md"), &append, b"# Log\n")),
        )
        .unwrap();

        let receipt_path = dir.path().join("r/log.md");
        let before_rollback_fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let br_h = std::sync::Arc::clone(&before_rollback_fired);
        let err = staged
            .commit_stepped_with_hook(
                |step| {
                    if step == 2 {
                        fs::write(&receipt_path, "# Log\n- outsider\n").unwrap();
                    }
                },
                |event| {
                    if matches!(event, super::SetCommitEvent::BeforeRollback) {
                        br_h.store(true, Ordering::SeqCst);
                    }
                },
            )
            .expect_err("receipt drift must fail");
        assert!(is_write_conflict(&err), "expected write_conflict: {err}");
        assert!(
            !before_rollback_fired.load(Ordering::SeqCst),
            "BeforeRollback must not fire when no content member was renamed"
        );
    }

    /// Run `body` with `hook` invoked right before each OS rename on this
    /// thread, clearing the slot even on panic.
    fn with_before_rename<T>(hook: impl FnMut(&Path) + 'static, body: impl FnOnce() -> T) -> T {
        super::with_before_rename(hook, body)
    }

    /// `create_file` lands via `rename_new`: a file another writer creates
    /// between the absence check and the rename stands untouched, the create
    /// refuses `AlreadyExists`, and its temp file is removed.
    #[test]
    fn create_file_keeps_a_file_born_before_its_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        let rel = Path::new("new/born.md");
        let dst = root.0.join(rel);
        let cand = model::candidate_of_batch("new/born.md", &set_validated("our birth"));

        let res = with_before_rename(
            move |target| {
                if target == dst {
                    fs::write(target, OUTSIDE).unwrap();
                }
            },
            || super::create_file(&root, rel, &cand),
        );

        let err = res.expect_err("a file born before the rename must refuse AlreadyExists");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err:?}");
        assert_eq!(fs::read_to_string(root.0.join(rel)).unwrap(), OUTSIDE);
        let leftovers: Vec<_> = fs::read_dir(root.0.join("new"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec!["born.md"], "temp file must be cleaned up");
    }

    /// `StagedCreate::commit` lands via `rename_new`: a file another writer
    /// creates between the absence check and the rename stands untouched and
    /// refuses `AlreadyExists`.
    #[test]
    fn staged_create_keeps_a_file_born_before_its_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        fs::create_dir_all(root.0.join("notes")).unwrap();
        let rel = Path::new("notes/born.md");
        let dst = root.0.join(rel);
        let cand = model::candidate_of_batch("notes/born.md", &set_validated("our birth"));
        let staged = stage_create(&root, rel, &cand).unwrap();

        let res = with_before_rename(
            move |target| {
                if target == dst {
                    fs::write(target, OUTSIDE).unwrap();
                }
            },
            || staged.commit(),
        );

        let err = res.expect_err("a file born before the rename must refuse AlreadyExists");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err:?}");
        assert_eq!(fs::read_to_string(root.0.join(rel)).unwrap(), OUTSIDE);
        let leftovers: Vec<_> = fs::read_dir(root.0.join("notes"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec!["born.md"], "temp file must be cleaned up");
    }

    /// A set's birth arm lands via `rename_new`: a file another writer creates
    /// between `verify_pre_image` and the rename stands untouched, earlier
    /// members roll back, and the refusal is a typed `write_conflict` naming
    /// the colliding birth path.
    #[test]
    fn set_birth_keeps_a_file_born_before_its_rename() {
        let (_dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let born_rel = Path::new("notes/born.md");
        let born_dst = root.0.join(born_rel);
        let born_cand = model::candidate_of_batch("notes/born.md", &set_validated("our birth"));
        let members = vec![
            SetMember {
                content_path: &rels[0],
                payload: SetPayload::Edit {
                    batch: &owned[0].0,
                    expected_content: SET_S0.as_bytes(),
                    candidate: &owned[0].1,
                },
            },
            SetMember {
                content_path: born_rel,
                payload: SetPayload::Birth {
                    candidate: &born_cand,
                },
            },
        ];
        let staged = stage_set(&root, &members, None).unwrap();

        let target_dst = born_dst.clone();
        let outcome = with_before_rename(
            move |target| {
                if target == target_dst {
                    fs::write(target, OUTSIDE).unwrap();
                }
            },
            || staged.commit(),
        );

        let err = outcome.expect_err("a birth colliding at rename must refuse write_conflict");
        assert!(is_write_conflict(&err), "typed write_conflict, got {err:?}");
        assert_eq!(
            super::write_conflict_path(&err),
            Some(born_dst.as_path()),
            "conflict must name the colliding birth path"
        );
        assert_eq!(fs::read_to_string(&born_dst).unwrap(), OUTSIDE);
        assert_eq!(
            fs::read_to_string(root.0.join(&rels[0])).unwrap(),
            SET_S0,
            "earlier member must roll back"
        );
    }

    /// SET GATE 5: the seam contract refuses fail-loud before any byte —
    /// fewer than two members, duplicate paths, a member-level receipt, a
    /// receipt path colliding with a content path.
    #[test]
    fn set_seam_contract_refuses_before_any_byte() {
        let (dir, root, rels) = set_workspace();
        let owned = set_batches(&rels);
        let append = receipt_append();

        // Fewer than two members.
        let one = set_members(&rels[..1], &owned[..1]);
        let err = apply_set(&root, &one, None).expect_err("one member refuses");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Duplicate content paths.
        let dup_rels = vec![rels[0].clone(), rels[0].clone()];
        let dup = set_members(&dup_rels, &owned[..2]);
        let err = apply_set(&root, &dup, None).expect_err("duplicate path refuses");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // A member-level receipt append (must be set-level).
        let with_receipt = validated(Some(receipt_append()));
        let cand = model::candidate_of_batch(&rels[0].to_string_lossy(), &with_receipt);
        let bad = vec![
            SetMember {
                content_path: &rels[0],
                payload: SetPayload::Edit {
                    batch: &with_receipt,
                    expected_content: PLAN_S0.as_bytes(),
                    candidate: &cand,
                },
            },
            SetMember {
                content_path: &rels[1],
                payload: SetPayload::Edit {
                    batch: &owned[1].0,
                    expected_content: SET_S0.as_bytes(),
                    candidate: &owned[1].1,
                },
            },
        ];
        let err = apply_set(&root, &bad, None).expect_err("member-level receipt refuses");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Receipt path collides with a content path.
        let two = set_members(&rels[..2], &owned[..2]);
        let err = apply_set(&root, &two, Some((&rels[0], &append)))
            .expect_err("receipt==content refuses");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Nothing anywhere moved.
        for rel in &rels {
            assert_eq!(
                fs::read(dir.path().join(rel)).unwrap(),
                SET_S0.as_bytes(),
                "seam refusals touch nothing"
            );
        }
    }

    /// GATE 1 (§6.5 crash honesty): a crash injected BETWEEN the two renames
    /// leaves content-without-receipt; a cold rebuild yields the correct root;
    /// the receipt lint finds the orphan intent.
    #[test]
    fn gate1_crash_between_renames_is_honest() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));

        // Stage both temps, commit only the content rename, then "crash" before
        // the receipt rename — the §6.5 window, driven deterministically.
        let staged = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();
        fs::rename(staged.content_tmp(), staged.content_dst()).unwrap();
        drop(staged);

        let content_disk = fs::read(dir.path().join(content_rel())).unwrap();
        let receipt_disk = fs::read(dir.path().join(receipt_rel())).unwrap();

        // (a) content COMMITTED, fully — atomic rename, never torn. Independent
        // oracle: std `str::replace`, not this crate's splice code.
        let expected_content = PLAN_S0.replace("ship by August", "ship by September");
        assert_eq!(
            content_disk,
            expected_content.as_bytes(),
            "content file is the full new bytes (atomic rename, never torn)"
        );
        // (b) receipt did NOT land: content-without-receipt (the stated window).
        assert_eq!(
            receipt_disk,
            RECEIPT_OLD.as_bytes(),
            "receipt file untouched — the crash window is content-without-receipt"
        );

        // (c) cold rebuild → correct root, never wrong data: the root re-derived
        // by walking the disk equals the honest root of exactly {content-new,
        // receipt-old}. Each file is fully-old-or-fully-new, so re-derive is honest.
        let honest = model::merkle_root(
            &[
                ("notes/plan.md", expected_content.as_bytes()),
                ("receipts/log.md", RECEIPT_OLD.as_bytes()),
            ],
            0,
        );
        assert_eq!(
            cold_root(&root),
            honest,
            "cold rebuild yields the correct root of the landed state"
        );

        // (d) the receipt lint finds the orphan: content edited, anchor absent.
        assert!(
            !receipt_recorded(&receipt_disk, RECEIPT_ANCHOR),
            "receipt lint finds the orphan intent (anchor missing from the receipt)"
        );
    }

    /// GATE 2 (tmp+fsync+rename, no in-place path): a crash BEFORE the content
    /// rename leaves the destination fully intact — the new bytes live only in a
    /// staged `.tmp`. An in-place writer would show new/partial bytes at the
    /// destination; this proves the write never touches the file in place.
    #[test]
    fn gate2_no_in_place_write_before_rename() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));

        let staged = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        // Destinations untouched while the batch is staged (pre-rename "crash").
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0.as_bytes(),
            "content destination UNTOUCHED before rename — no in-place write"
        );
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            RECEIPT_OLD.as_bytes(),
            "receipt destination UNTOUCHED before rename — no in-place write"
        );
        // The new bytes exist, but only in staged temps beside each destination.
        assert!(
            any_tmp_in(&dir.path().join("notes")),
            "content new bytes live in a staged .tmp (tmp+fsync+rename)"
        );
        assert!(
            any_tmp_in(&dir.path().join("receipts")),
            "receipt new bytes live in a staged .tmp (tmp+fsync+rename)"
        );
        drop(staged);
    }

    /// The full two-file commit: both renames land — content edited AND receipt
    /// appended verbatim — and the lint now finds the anchor (no orphan). No
    /// staged temps survive a clean commit.
    #[test]
    fn full_commit_lands_both_files() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));

        apply_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0
                .replace("ship by August", "ship by September")
                .as_bytes(),
        );
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            format!("{RECEIPT_OLD}{RECEIPT_LINE}").as_bytes(),
            "receipt line appended at EOF, verbatim"
        );
        assert!(
            receipt_recorded(
                &fs::read(dir.path().join(receipt_rel())).unwrap(),
                RECEIPT_ANCHOR
            ),
            "after a full commit the receipt records the anchor — no orphan"
        );
        assert!(!any_tmp_in(&dir.path().join("notes")));
        assert!(!any_tmp_in(&dir.path().join("receipts")));
    }

    /// A receipt-less batch commits the content file alone (receipts are
    /// per-request, §6.1) — `receipt_path` `None` pairs with `batch.receipt()`
    /// `None`.
    #[test]
    fn content_only_commit() {
        let (dir, root) = workspace();
        let vb = validated(None);

        apply_batch(
            &root,
            &content_rel(),
            None,
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0
                .replace("ship by August", "ship by September")
                .as_bytes(),
        );
        // The receipt file is untouched (no receipt in the batch).
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            RECEIPT_OLD.as_bytes()
        );
    }

    /// A batch with no edits — a run step's completion receipt — appends the
    /// receipt and leaves the content file alone: same bytes, same inode (no
    /// rename onto it), and no staged temp left beside it.
    #[cfg(unix)]
    #[test]
    fn an_edit_free_batch_leaves_the_content_file_alone() {
        use std::os::unix::fs::MetadataExt as _;
        let (dir, root) = workspace();
        let doc = model::build(PLAN_S0.to_string(), syntax::parse(PLAN_S0));
        let req = model::SpliceRequest {
            if_root: None,
            edits: Vec::new(),
            engine: None,
        };
        let vb = match model::validate_batch(&doc, None, &req, Some(receipt_append())) {
            model::SpliceVerdict::Validated(vb) => vb,
            other => panic!("an edit-free batch validates, got {other:?}"),
        };
        let page = dir.path().join(content_rel());
        let inode_before = fs::metadata(&page).unwrap().ino();

        apply_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        assert_eq!(fs::read(&page).unwrap(), PLAN_S0.as_bytes());
        assert_eq!(
            fs::metadata(&page).unwrap().ino(),
            inode_before,
            "nothing was renamed onto the content file"
        );
        assert!(!any_tmp_in(&dir.path().join("notes")));
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            format!("{RECEIPT_OLD}{RECEIPT_LINE}").as_bytes(),
            "the receipt still lands"
        );
    }

    /// Seam contract: the batch reaching `fs` is the sealed
    /// token (obtained only via `validate_batch`), and the presence-mismatch /
    /// same-file guards refuse fail-loud BEFORE any write.
    #[test]
    fn seam_contract_guards_fail_loud() {
        let (_dir, root) = workspace();
        let with_receipt = validated(Some(receipt_append())); // batch.receipt = Some
        let no_receipt = validated(None); // batch.receipt = None

        // (1) batch has a receipt but no path supplied.
        assert_eq!(
            apply_batch(
                &root,
                &content_rel(),
                None,
                &with_receipt,
                PLAN_S0.as_bytes(),
                &candidate(&with_receipt),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput,
        );
        // (2) path supplied but the batch has no receipt.
        assert_eq!(
            apply_batch(
                &root,
                &content_rel(),
                Some(&receipt_rel()),
                &no_receipt,
                PLAN_S0.as_bytes(),
                &candidate(&no_receipt),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput,
        );
        // (3) same-file receipt would clobber the content rename.
        assert_eq!(
            apply_batch(
                &root,
                &content_rel(),
                Some(&content_rel()),
                &with_receipt,
                PLAN_S0.as_bytes(),
                &candidate(&with_receipt),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput,
        );
    }

    /// `apply_batch`'s candidate must BE the splice result: its bytes are
    /// computed from the batch, so a caller could otherwise satisfy the type
    /// with any document it happened to hold. Both halves are asserted — the
    /// same call with the true candidate commits.
    #[test]
    fn apply_batch_refuses_a_candidate_that_is_not_the_splice_result() {
        let (dir, root) = workspace();
        let vb = validated(None);

        // An honestly-minted candidate of the wrong bytes — only the tie is
        // broken, nothing about the type is forged.
        let impostor = model::candidate_of_body("notes/plan.md", "# Not this batch\n".to_owned());
        let err = apply_batch(
            &root,
            &content_rel(),
            None,
            &vb,
            PLAN_S0.as_bytes(),
            &impostor,
        )
        .expect_err("a candidate that is not the splice result must refuse");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!is_write_conflict(&err), "misuse is not the conflict class");
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0.as_bytes(),
            "the refusal committed NOTHING — not even a staged temp reached the destination"
        );
        assert!(!any_tmp_in(&dir.path().join("notes")));

        // The identical call with the true candidate lands, so the refusal
        // above discriminates rather than blocks.
        apply_batch(
            &root,
            &content_rel(),
            None,
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .expect("the true candidate commits");
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0
                .replace("ship by August", "ship by September")
                .as_bytes(),
        );
    }

    /// d2 §2.5 C3 birth: `create_file` lands a NEW file's bytes (tmp+fsync+
    /// rename), makes its parent subtree, and `walk` then sees it.
    #[test]
    fn create_file_births_a_new_file() {
        let (dir, root) = workspace();
        super::create_file(
            &root,
            Path::new("births/fresh.md"),
            &model::candidate_of_body("births/fresh.md", "# Fresh\n".to_owned()),
        )
        .unwrap();
        assert_eq!(
            fs::read(dir.path().join("births/fresh.md")).unwrap(),
            b"# Fresh\n",
        );
        assert!(
            walk(&root)
                .unwrap()
                .contains(&PathBuf::from("births/fresh.md")),
            "the born file is addressable via walk"
        );
        // no staged temp survives a clean birth.
        assert!(!any_tmp_in(&dir.path().join("births")));
    }

    /// The `if_absent` CAS at the disk edge: `create_file` on an occupied path
    /// refuses `AlreadyExists` and leaves the existing bytes untouched (no
    /// clobber, no partial write).
    #[test]
    fn create_file_refuses_when_occupied() {
        let (dir, root) = workspace();
        let err = super::create_file(
            &root,
            &content_rel(),
            &model::candidate_of_body("notes/plan.md", "OVERWRITE".to_owned()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0.as_bytes(),
            "the occupant is untouched — the birth refused before any byte",
        );
    }

    /// d2 §2.5 C3 death: `remove_file` deletes the file (walk no longer sees
    /// it); removing an absent path is `NotFound`.
    #[test]
    fn remove_file_deletes_then_missing_is_not_found() {
        let (_dir, root) = workspace();
        super::remove_file(&root, &content_rel()).unwrap();
        assert!(
            !walk(&root).unwrap().contains(&content_rel()),
            "the removed file is gone from walk"
        );
        assert_eq!(
            super::remove_file(&root, &content_rel())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
            "removing what is already gone is NotFound",
        );
    }

    /// `append_line` creates the page on first append (parent dirs and all),
    /// then appends at EOF — verbatim line plus one `\n` terminator each.
    #[test]
    fn append_line_creates_then_appends_at_eof() {
        let (dir, root) = workspace();
        let page = Path::new("meridian/appended.md");
        super::append_line(&root, page, "- first").unwrap();
        super::append_line(&root, page, "- second").unwrap();
        assert_eq!(
            fs::read(dir.path().join(page)).unwrap(),
            b"- first\n- second\n",
            "each rendered line is appended verbatim with one terminator",
        );
    }

    // ── TOCTOU external-writer conflicts, driven deterministically ──────────
    // ── through the stage/commit seam ───────────────────────────────────────

    /// External overwrite: an out-of-band writer replaces the content
    /// file between staging (validate) and the rename — the commit refuses the
    /// typed write-conflict, the external bytes SURVIVE untouched (never
    /// clobbered by stale validated spans), the receipt never lands, and no
    /// staged temp litters the tree.
    #[test]
    fn d8_external_overwrite_refuses_write_conflict() {
        const EXTERNAL: &str = "# Rewritten by an external editor\n";
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));
        let staged = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        // The out-of-band writer lands AFTER validate/stage, BEFORE the rename.
        fs::write(dir.path().join(content_rel()), EXTERNAL).unwrap();

        let err = staged.commit().expect_err("drifted bytes must refuse");
        assert!(
            is_write_conflict(&err),
            "the refusal is the TYPED write-conflict, not a generic io error: {err}"
        );
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            EXTERNAL.as_bytes(),
            "the external writer's bytes survive — nothing was renamed over them"
        );
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            RECEIPT_OLD.as_bytes(),
            "the receipt never lands on a refused commit (no half-commit)"
        );
        assert!(
            !any_tmp_in(&dir.path().join("notes")) && !any_tmp_in(&dir.path().join("receipts")),
            "a refused commit cleans its staged temps"
        );
    }

    /// External delete: the content file VANISHES between staging and
    /// the rename. A blind rename would silently resurrect the (stale-derived)
    /// bytes over the deletion — instead the commit refuses the typed conflict
    /// and the path stays deleted.
    #[test]
    fn d8_external_delete_refuses_write_conflict() {
        let (dir, root) = workspace();
        let vb = validated(None);
        let staged = stage_batch(
            &root,
            &content_rel(),
            None,
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        fs::remove_file(dir.path().join(content_rel())).unwrap();

        let err = staged.commit().expect_err("a vanished target must refuse");
        assert!(is_write_conflict(&err), "typed write-conflict: {err}");
        assert!(
            !dir.path().join(content_rel()).exists(),
            "the deletion survives — the commit did not resurrect stale bytes"
        );
        assert!(!any_tmp_in(&dir.path().join("notes")));
    }

    /// Two in-process writers, same destinations, no flock: both stage against
    /// the same pre-image; the first rename lands; the second verify refuses
    /// `write_conflict`. Under B this pre-image compare is what refuses the
    /// second writer inside the one authority — content+receipt cannot become
    /// silent loss (merged-plan §4.7 crash honesty).
    #[test]
    fn pre_image_verify_refuses_the_second_in_process_writer() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));
        let first = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();
        let second = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        first.commit().expect("first writer lands");
        let err = second
            .commit()
            .expect_err("second writer must refuse the moved pre-image");
        assert!(
            is_write_conflict(&err),
            "typed write-conflict is the second-writer refusal: {err}"
        );

        let content = fs::read(dir.path().join(content_rel())).unwrap();
        let receipt = fs::read(dir.path().join(receipt_rel())).unwrap();
        let expected_content = PLAN_S0.replace("ship by August", "ship by September");
        assert_eq!(content, expected_content.as_bytes(), "exactly one landing");
        assert!(
            receipt_recorded(&receipt, RECEIPT_ANCHOR),
            "the first writer's receipt landed; the second did not append another"
        );
        assert_eq!(
            receipt
                .windows(RECEIPT_LINE.len())
                .filter(|w| *w == RECEIPT_LINE.as_bytes())
                .count(),
            1,
            "the pairing is one content + one receipt row, never two"
        );
    }

    /// Receipt moved before staging: the receipt file gained rows
    /// between the append's render (span = len..len against the THEN bytes)
    /// and the commit. Blind application would land the row MID-file; the
    /// reconcile refuses the typed conflict and nothing — content included —
    /// lands.
    #[test]
    fn d8_receipt_grown_before_stage_refuses_write_conflict() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append())); // span pinned to RECEIPT_OLD's EOF

        // An out-of-band append moves the receipt EOF past the rendered span.
        fs::write(
            dir.path().join(receipt_rel()),
            format!("{RECEIPT_OLD}- foreign row ^r-000042\n"),
        )
        .unwrap();

        let err = apply_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .expect_err("a moved receipt must refuse");
        assert!(is_write_conflict(&err), "typed write-conflict: {err}");
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0.as_bytes(),
            "content did not land either — the refusal commits NOTHING"
        );
    }

    /// Receipt shrunk: the receipt file was truncated below the rendered span
    /// offset — the same typed conflict refusal, never a panic (a blind
    /// `apply_spans` would slice out of bounds).
    #[test]
    fn d8_receipt_shrunk_refuses_write_conflict_not_panic() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));
        fs::write(dir.path().join(receipt_rel()), "#").unwrap(); // shorter than span.start

        let err = apply_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .expect_err("a truncated receipt must refuse, not panic");
        assert!(is_write_conflict(&err), "typed write-conflict: {err}");
    }

    /// Receipt drifts between stage and rename: the receipt gains a
    /// row after staging but before the renames. The pre-rename verify catches
    /// it BEFORE the content rename — refusing the whole commit, never landing
    /// content while dropping the foreign receipt row.
    #[test]
    fn d8_receipt_grown_after_stage_refuses_before_content_rename() {
        let (dir, root) = workspace();
        let vb = validated(Some(receipt_append()));
        let staged = stage_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .unwrap();

        let foreign = format!("{RECEIPT_OLD}- foreign row ^r-000042\n");
        fs::write(dir.path().join(receipt_rel()), &foreign).unwrap();

        let err = staged.commit().expect_err("a drifted receipt must refuse");
        assert!(is_write_conflict(&err), "typed write-conflict: {err}");
        assert_eq!(
            fs::read(dir.path().join(content_rel())).unwrap(),
            PLAN_S0.as_bytes(),
            "content was NOT renamed — both verifies run before the first rename"
        );
        assert_eq!(
            fs::read(dir.path().join(receipt_rel())).unwrap(),
            foreign.as_bytes(),
            "the foreign receipt row survives"
        );
    }

    /// The write flock contends across independent acquires (flock is
    /// per-open-file-description — even in one process), refuses fast with
    /// `WouldBlock` (never waits), is re-acquirable after release, and mints
    /// `.meridian/write.lock` on first use.
    #[test]
    fn write_lock_contends_releases_and_creates_sentinel() {
        let (dir, root) = workspace();
        let held = super::WriteLock::acquire(&root).expect("first acquire");
        assert!(
            dir.path().join(".meridian/write.lock").exists(),
            "the lockfile is minted on first use"
        );
        let contend = super::WriteLock::acquire(&root)
            .expect_err("a held write lock refuses a second acquire");
        assert_eq!(
            contend.kind(),
            io::ErrorKind::WouldBlock,
            "contention is WouldBlock (LOCK_NB — a fast refusal, never a wait)"
        );
        drop(held);
        drop(super::WriteLock::acquire(&root).expect("released lock is re-acquirable"));
    }

    /// `write-lock-recreates-root` P1 (`HEAD=d188a061`): calling
    /// `WriteLock::acquire_within` against a moved or deleted workspace root
    /// must create `.meridian` single-level only, returning `NotFound` and
    /// creating nothing (never resurrecting the missing root as a ghost
    /// directory with `.meridian/write.lock`).
    #[test]
    fn write_lock_acquire_missing_root_returns_not_found_and_creates_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("moved-away-ws");
        assert!(!missing.exists());

        let root = WorkspaceRoot(missing.clone());
        let err = super::WriteLock::acquire_within(&root, std::time::Duration::from_millis(50))
            .expect_err("acquire_within on a missing root must fail with NotFound");
        assert_eq!(
            err.kind(),
            io::ErrorKind::NotFound,
            "expected NotFound on missing root, got {err:?}"
        );
        assert!(
            !missing.exists(),
            "acquire_within must NOT recreate a missing workspace root as a ghost directory"
        );
    }

    /// Seam contract: a REPLACING receipt span (non-empty) is misuse of the
    /// EOF-append discipline — `InvalidInput` fail-loud, distinct from the
    /// conflict class.
    #[test]
    fn receipt_replacing_span_is_invalid_input() {
        let (_dir, root) = workspace();
        let vb = validated(Some(model::ReceiptAppend {
            span: 0..RECEIPT_OLD.len(), // replaces, not appends
            text: RECEIPT_LINE.to_string(),
        }));
        let err = apply_batch(
            &root,
            &content_rel(),
            Some(&receipt_rel()),
            &vb,
            PLAN_S0.as_bytes(),
            &candidate(&vb),
        )
        .expect_err("a replacing receipt span must refuse");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!is_write_conflict(&err), "misuse is not the conflict class");
    }

    /// The staging path is uniquely named per call (pid + nanos + monotone seq)
    /// so concurrent or retried commits never collide on a temp — and it is
    /// walk-invisible (`.tmp`, not `.md`).
    #[test]
    fn temp_paths_are_unique_and_walk_invisible() {
        let before = TEMP_SEQ.load(Ordering::Relaxed);
        let a = temp_path_for(Path::new("/w/notes/plan.md"));
        let b = temp_path_for(Path::new("/w/notes/plan.md"));
        assert_ne!(a, b, "each staging path is unique");
        assert!(TEMP_SEQ.load(Ordering::Relaxed) > before);
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with('.') && name.ends_with(".tmp"));
            assert_ne!(
                p.extension().and_then(|e| e.to_str()),
                Some("md"),
                "staging temp must be outside the .md walk"
            );
        }
    }

    // ── the USER rung of the scope ladder ─────────────────────────────────────

    /// A user scope: `MERIDIAN.md` at its root, `rules/` beneath it. Returns the
    /// tempdir (kept alive by the caller) and the anchor path.
    fn user_scope() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let anchor = dir.path().join("MERIDIAN.md");
        fs::write(&anchor, "---\ntype: meridian-config\n---\n").unwrap();
        fs::create_dir_all(dir.path().join(USER_RULES_DIR)).unwrap();
        (dir, anchor)
    }

    fn spellings(pages: &super::DomainFiles) -> Vec<&str> {
        pages.iter().map(|(page, _)| page.as_str()).collect()
    }

    /// No `MERIDIAN.md` ⇒ an empty user layer. The fixture holds both a
    /// `rules/` tree of candidates and a `$HOME`-shaped sibling tree a widened
    /// walk would read; neither is reached.
    #[test]
    fn an_absent_anchor_yields_an_empty_user_layer_and_walks_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("rules")).unwrap();
        fs::write(dir.path().join("rules/notify.md"), "---\nid: x\n---\n").unwrap();
        fs::create_dir_all(dir.path().join("Documents/deep")).unwrap();
        fs::write(dir.path().join("Documents/deep/notes.md"), "# notes\n").unwrap();

        let pages = user_rule_pages(&dir.path().join("MERIDIAN.md")).expect("an answer");
        assert!(
            pages.is_empty(),
            "no anchor ⇒ no user scope ⇒ no user-layer rules, never a home-directory walk"
        );
    }

    /// An anchor that is a DIRECTORY, not a file, is equally not an anchor.
    #[test]
    fn a_directory_where_the_anchor_should_be_is_not_an_anchor() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("MERIDIAN.md")).unwrap();
        assert_eq!(
            user_rule_pages(&dir.path().join("MERIDIAN.md")).expect("an answer"),
            [] as [(String, Vec<u8>); 0]
        );
    }

    /// A declared user scope with no `rules/` directory is an empty layer, not an
    /// I/O failure — a machine may declare a user scope and register nothing.
    #[test]
    fn a_declared_scope_without_a_rules_directory_is_empty_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let anchor = dir.path().join("MERIDIAN.md");
        fs::write(&anchor, "---\ntype: meridian-config\n---\n").unwrap();
        assert_eq!(
            user_rule_pages(&anchor).expect("an answer"),
            [] as [(String, Vec<u8>); 0]
        );
    }

    /// The layer is `rules/**.md`, spelled relative to the user scope, sorted,
    /// with the bytes verbatim — and nothing outside `rules/` is offered, however
    /// rule-shaped it looks.
    #[test]
    fn the_user_layer_is_the_rules_tree_spelled_from_the_user_scope() {
        let (dir, anchor) = user_scope();
        fs::create_dir_all(dir.path().join("rules/nested")).unwrap();
        fs::write(dir.path().join("rules/notify.md"), "notify bytes\n").unwrap();
        fs::write(dir.path().join("rules/audit.md"), "audit bytes\n").unwrap();
        fs::write(dir.path().join("rules/nested/deep.md"), "deep bytes\n").unwrap();
        // Outside `rules/`: a page at the user scope root, and one in a sibling
        // directory. Neither is a user-layer candidate.
        fs::write(dir.path().join("loose.md"), "---\nid: loose\n---\n").unwrap();
        fs::create_dir_all(dir.path().join("notes")).unwrap();
        fs::write(dir.path().join("notes/other.md"), "---\nid: other\n---\n").unwrap();

        let pages = user_rule_pages(&anchor).expect("the layer");
        assert_eq!(
            spellings(&pages),
            vec!["rules/audit.md", "rules/nested/deep.md", "rules/notify.md"],
            "`rules/**.md` only, sorted, spelled from the user scope"
        );
        assert_eq!(pages[2].1, b"notify bytes\n", "bytes verbatim");
    }

    /// The md-only + dot-segment floor (§12.1) holds on this rung too: a
    /// non-markdown file never registers, and a dot-prefixed file or directory is
    /// outside the domain at any depth.
    #[test]
    fn the_md_only_and_dot_segment_floor_holds_on_the_user_rung() {
        let (dir, anchor) = user_scope();
        fs::write(dir.path().join("rules/real.md"), "real\n").unwrap();
        fs::write(dir.path().join("rules/notes.txt"), "not markdown\n").unwrap();
        fs::write(dir.path().join("rules/.hidden.md"), "dot file\n").unwrap();
        fs::create_dir_all(dir.path().join("rules/.obsidian")).unwrap();
        fs::write(dir.path().join("rules/.obsidian/x.md"), "dot dir\n").unwrap();

        assert_eq!(
            spellings(&user_rule_pages(&anchor).expect("the layer")),
            vec!["rules/real.md"]
        );
    }
}

/// Design tests for [`domain_stat_signature`]: the cheap change signal that
/// replaced a per-second read of the whole corpus.
#[cfg(test)]
mod stat_signature_tests {
    use super::{WorkspaceRoot, domain_snapshot, domain_stat_signature};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, body) in files {
            let path = tmp.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let root = WorkspaceRoot(fs::canonicalize(tmp.path()).unwrap());
        (tmp, root)
    }

    /// The gate the pre-warm skip rests on: an untouched corpus signs the same
    /// twice, so a sweep can tell "nothing moved" from "something did".
    #[test]
    fn an_untouched_corpus_signs_the_same_twice() {
        let (_tmp, root) = workspace(&[("a.md", "# A\n"), ("sub/b.md", "# B\n")]);
        let first = domain_stat_signature(&root).unwrap();
        assert_eq!(
            first,
            domain_stat_signature(&root).unwrap(),
            "a quiet corpus must sign identically, or the skip never fires"
        );
    }

    /// And the other half: a signal that never changes would freeze pre-warm
    /// permanently. Size, path set, and mtime each move it.
    #[test]
    fn every_kind_of_corpus_change_moves_the_signature() {
        let (tmp, root) = workspace(&[("a.md", "# A\n")]);
        let base = domain_stat_signature(&root).unwrap();

        fs::write(tmp.path().join("a.md"), "# A grown longer\n").unwrap();
        let grown = domain_stat_signature(&root).unwrap();
        assert_ne!(base, grown, "a changed file size must move the signature");

        fs::write(tmp.path().join("b.md"), "# B\n").unwrap();
        let added = domain_stat_signature(&root).unwrap();
        assert_ne!(grown, added, "a new domain file must move the signature");

        fs::remove_file(tmp.path().join("b.md")).unwrap();
        let removed = domain_stat_signature(&root).unwrap();
        assert_ne!(
            added, removed,
            "a removed domain file must move the signature"
        );
        assert_eq!(grown, removed, "and removal must return to the prior shape");
    }

    /// The signal reads no file content: a domain file with no read permission
    /// is invisible to `domain_snapshot` (it fails) and fully visible here.
    #[test]
    fn the_signature_stats_the_corpus_without_reading_a_byte_of_it() {
        let (tmp, root) = workspace(&[("a.md", "# A\n")]);
        let readable = domain_stat_signature(&root).unwrap();

        let secret = tmp.path().join("a.md");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

        assert!(
            domain_snapshot(&root).is_err(),
            "the content fold must need read permission — otherwise this test proves nothing"
        );
        assert_eq!(
            domain_stat_signature(&root).unwrap(),
            readable,
            "the stat signal must not depend on reading the bytes"
        );

        fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

/// Design tests for the two degradation grains. A member the snapshot cannot
/// READ refuses the whole corpus and names its scope and offending member
/// ([`CorpusMemberError`]) — no bytes, no leaf hash, nothing to degrade to. A
/// member that reads but is not UTF-8 degrades PER-FILE (node-rev-merkle-spec
/// §3): the parse skips it and reports it, and the corpus serves.
#[cfg(test)]
mod corpus_refusal_tests {
    use super::{WorkspaceRoot, build_corpus, corpus_member_error, domain_snapshot};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn workspace(files: &[(&str, &[u8])]) -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, bytes) in files {
            let path = tmp.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let root = WorkspaceRoot(fs::canonicalize(tmp.path()).unwrap());
        (tmp, root)
    }

    /// One poison member is skipped and REPORTED, never fatal: the healthy
    /// member parses, the poison member serves no spans/nodes, and the
    /// unserved slot names member and condition so a face asked for it
    /// directly can mint the per-file `invalid_utf8`.
    #[test]
    fn a_poison_member_is_skipped_and_reported_not_fatal() {
        let (_tmp, root) = workspace(&[
            ("healthy.md", b"# Healthy\n".as_slice()),
            ("notes/poison.md", b"# P\n\xff\xfe\n".as_slice()),
        ]);
        let (files, _) = domain_snapshot(&root).unwrap();
        let (_index, docs, unserved) = build_corpus(files);

        assert!(docs.contains_key("healthy.md"), "the healthy member parses");
        assert!(
            !docs.contains_key("notes/poison.md"),
            "the poison member serves no spans/nodes"
        );
        let condition = unserved
            .get("notes/poison.md")
            .expect("the skipped member is reported, keyed by its path");
        assert!(condition.contains("UTF-8"), "condition: {condition}");
    }

    /// The other corpus-scoped class: a member the snapshot cannot READ refuses
    /// the whole snapshot, so that refusal names the member too — the raw OS
    /// error carries no path at all.
    #[test]
    fn an_unreadable_member_is_named_by_the_snapshot_refusal() {
        let (tmp, root) = workspace(&[
            ("healthy.md", b"# Healthy\n".as_slice()),
            ("sub/secret.md", b"# S\n".as_slice()),
        ]);
        let secret = tmp.path().join("sub/secret.md");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

        let err = domain_snapshot(&root).unwrap_err();
        let member = corpus_member_error(&err).expect("the typed locus rides the error");
        assert_eq!(member.member, "sub/secret.md");
        assert!(
            err.to_string().contains("sub/secret.md"),
            "the message names the member: {err}"
        );

        fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// A healthy corpus is untouched by the refusal plumbing: it parses, and
    /// nothing is reported unserved.
    #[test]
    fn a_healthy_corpus_still_parses() {
        let (_tmp, root) = workspace(&[("a.md", b"# A\n".as_slice())]);
        let (files, _) = domain_snapshot(&root).unwrap();
        let (_index, docs, unserved) = build_corpus(files);
        assert_eq!(docs.len(), 1);
        assert!(unserved.is_empty());
    }
}

#[cfg(test)]
mod domain_cache_tests {
    //! The currency memo: same root as the byte-derived fold, reading only what
    //! moved (`docs/run-plane.md` § What an entry costs).

    use super::{DomainCache, WorkspaceRoot, domain_snapshot};
    use std::fs;

    fn workspace(files: &[(&str, &[u8])]) -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, bytes) in files {
            let path = tmp.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let root = WorkspaceRoot(fs::canonicalize(tmp.path()).unwrap());
        (tmp, root)
    }

    /// Write `bytes` to `rel` and force a distinguishable mtime — a test that
    /// rewrites a file inside one filesystem timestamp tick would be asserting
    /// the memo's blind spot, not its behaviour.
    fn rewrite(root: &WorkspaceRoot, rel: &str, bytes: &[u8]) {
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(root.0.join(rel), bytes).unwrap();
    }

    /// merkle-spec §6.7 detect row: the push plane's backstop names exactly
    /// what moved under the memo without the event stream (a changed member,
    /// a vanished one, a new one), and nothing the memo already holds. An
    /// own-write overlay carries a spoiled key, so the backstop re-reads it;
    /// its bytes match the overlaid digest, so it is not named.
    #[test]
    fn the_backstop_names_exactly_what_moved_under_the_memo() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n"),
            ("b.md", b"# B\n"),
            ("c.md", b"# C\n"),
            ("sub/d.md", b"# D\n"),
        ]);
        let mut memo = DomainCache::new();
        memo.root(&root).unwrap();
        rewrite(&root, "sub/d.md", b"# D overlaid\n");
        assert!(
            memo.overlay_leaf(
                std::path::Path::new("sub/d.md"),
                model::leaf_digest(b"# D overlaid\n")
            )
            .unwrap()
        );

        let snapshot = memo.backstop_snapshot(&root).expect("a baseline landed");
        rewrite(&root, "a.md", b"# A silently changed\n");
        fs::remove_file(root.0.join("b.md")).unwrap();
        fs::write(root.0.join("sub/e.md"), b"# E\n").unwrap();

        let mut movers = super::backstop_movers(&root, &snapshot).unwrap();
        movers.sort();
        assert_eq!(
            movers,
            ["a.md", "b.md", "sub/e.md"]
                .map(std::path::PathBuf::from)
                .to_vec(),
            "changed, vanished and new members only; c.md and the overlaid d.md are current"
        );
    }

    /// The whole point: the memo's root IS the byte-derived root, at every
    /// state of the tree. If these two ever disagreed the daemon would stamp
    /// answers with a token the commit guard refuses.
    #[test]
    fn the_memo_root_equals_the_byte_derived_root_through_every_change() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("notes/b.md", b"# B\n".as_slice()),
            ("notes/deep/c.md", b"# C\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();

        let agrees = |cache: &mut DomainCache, at: &str| {
            let memo = cache.root(&root).unwrap();
            let bytes = domain_snapshot(&root).unwrap().1;
            assert_eq!(memo, bytes, "memo and byte fold disagree {at}");
            memo
        };

        let r0 = agrees(&mut cache, "at rest");

        rewrite(&root, "notes/b.md", b"# B changed\n");
        let r1 = agrees(&mut cache, "after a modify");
        assert_ne!(r0, r1, "a modified member moves the root");

        fs::write(root.0.join("notes/d.md"), b"# D\n").unwrap();
        let r2 = agrees(&mut cache, "after an add");
        assert_ne!(r1, r2, "an added member moves the root");

        fs::remove_file(root.0.join("notes/d.md")).unwrap();
        let r3 = agrees(&mut cache, "after a delete");
        assert_ne!(r2, r3, "a removed member moves the root");
        assert_eq!(r1, r3, "removing the addition restores the earlier root");

        fs::remove_file(root.0.join("notes/deep/c.md")).unwrap();
        agrees(&mut cache, "after emptying a subtree");
    }

    /// The cost claim, measured rather than timed: a currency pass over an
    /// unchanged corpus reads ZERO members, and one over a corpus with one
    /// changed member reads exactly that one.
    #[test]
    fn a_currency_pass_reads_only_what_moved() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("b.md", b"# B\n".as_slice()),
            ("c.md", b"# C\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();

        cache.root(&root).unwrap();
        assert_eq!(
            cache.leaves_read(),
            3,
            "a cold memo reads every member once"
        );

        cache.root(&root).unwrap();
        cache.root(&root).unwrap();
        assert_eq!(
            cache.leaves_read(),
            3,
            "an unchanged corpus is re-folded without reading a single byte"
        );

        rewrite(&root, "b.md", b"# B changed\n");
        cache.root(&root).unwrap();
        assert_eq!(
            cache.leaves_read(),
            4,
            "one moved member costs one read, not a corpus"
        );
    }

    /// The listing memo's own cost claim, and its safety claim, in one test:
    /// an unchanged tree is not re-enumerated, and a directory that GAINED a
    /// member is — because that is what a directory's own timestamps record.
    ///
    /// The safety half is the one that matters. A listing memo that missed a
    /// new file would leave it out of the fold, and the daemon would serve a
    /// root describing a corpus that no longer exists.
    #[test]
    fn an_unchanged_directory_is_not_re_enumerated_but_a_grown_one_is() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("notes/b.md", b"# B\n".as_slice()),
            ("notes/deep/c.md", b"# C\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();

        cache.root(&root).unwrap();
        assert_eq!(
            cache.listings(),
            3,
            "a cold memo enumerates every directory: root, notes, notes/deep"
        );

        let quiet = cache.root(&root).unwrap();
        assert_eq!(
            cache.listings(),
            3,
            "an unchanged tree is re-folded without a single read_dir"
        );

        // A new member moves its OWN directory's timestamps and no other's.
        rewrite(&root, "notes/new.md", b"# New\n");
        let grown = cache.root(&root).unwrap();
        assert_ne!(quiet, grown, "the new member is in the fold");
        assert_eq!(
            grown,
            domain_snapshot(&root).unwrap().1,
            "and the fold still agrees with the byte-derived root"
        );
        assert_eq!(
            cache.listings(),
            4,
            "exactly one directory was re-enumerated — the one that grew"
        );
    }

    /// A same-size rewrite is the case a size-only check would miss. It must
    /// move the root: this is the property the whole mechanism rests on.
    #[test]
    fn a_same_size_rewrite_still_moves_the_root() {
        let (_tmp, root) = workspace(&[("a.md", b"# AAA\n".as_slice())]);
        let mut cache = DomainCache::new();
        let before = cache.root(&root).unwrap();

        rewrite(&root, "a.md", b"# BBB\n");
        assert_eq!(
            fs::metadata(root.0.join("a.md")).unwrap().len(),
            6,
            "the rewrite is the same size"
        );

        let after = cache.root(&root).unwrap();
        assert_ne!(before, after, "a same-size rewrite is not invisible");
        assert_eq!(
            after,
            domain_snapshot(&root).unwrap().1,
            "and it agrees with the byte fold"
        );
    }

    /// The memo holds one generation and never outlives its corpus: a member
    /// that is deleted is dropped, so re-creating it with different content
    /// cannot be answered from the digest it used to have.
    #[test]
    fn a_deleted_member_is_dropped_not_remembered() {
        let (_tmp, root) = workspace(&[("a.md", b"# A\n".as_slice())]);
        let mut cache = DomainCache::new();
        let with_a = cache.root(&root).unwrap();

        fs::remove_file(root.0.join("a.md")).unwrap();
        let without_a = cache.root(&root).unwrap();
        assert_ne!(with_a, without_a, "the deletion is observed");

        rewrite(&root, "a.md", b"# A different\n");
        let reborn = cache.root(&root).unwrap();
        assert_ne!(reborn, with_a, "the reborn file is not the remembered one");
        assert_eq!(
            reborn,
            domain_snapshot(&root).unwrap().1,
            "and it agrees with the byte fold"
        );
    }

    /// `overlay_membership` imposes the commit's own Domain on current leaves:
    /// departed members drop, a foreign rewrite of a remaining member stays
    /// out, and no member is read.
    #[test]
    fn overlay_membership_filters_current_leaves_without_a_disk_walk() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
            ("notes/b.md", b"# B\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let reads_before = cache.leaves_read();

        // A foreign racer of a remaining member — a re-observe would absorb it.
        fs::write(root.0.join("notes/b.md"), b"# B raced\n").unwrap();

        let config = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        assert!(
            cache
                .overlay_leaf(
                    std::path::Path::new("meridian/domain.md"),
                    model::leaf_digest(config.as_bytes()),
                )
                .unwrap()
        );
        assert!(
            cache
                .overlay_membership(super::domain::Scope::markdown(config))
                .unwrap()
        );
        assert_eq!(
            cache.leaves_read(),
            reads_before,
            "membership overlay reads no member"
        );

        let leaves = cache.leaf_digests();
        assert!(
            !leaves.contains_key(std::path::Path::new("drafts/x.md")),
            "the new ignore law drops drafts/"
        );
        assert_eq!(
            leaves.get(std::path::Path::new("notes/b.md")),
            Some(&model::leaf_digest(b"# B\n")),
            "a foreign racer of a remaining member stays out"
        );

        let refs: Vec<(&[u8], [u8; 32])> = [
            (
                super::hash_name(std::path::Path::new("a.md")),
                model::leaf_digest(b"# A\n"),
            ),
            (
                super::hash_name(std::path::Path::new("notes/b.md")),
                model::leaf_digest(b"# B\n"),
            ),
            (
                super::hash_name(std::path::Path::new("meridian/domain.md")),
                model::leaf_digest(config.as_bytes()),
            ),
        ]
        .into_iter()
        .collect();
        let expected = super::served_root(
            &refs,
            super::domain::Domain::from_markdown(config).version(),
        );
        assert_eq!(cache.overlay_root().unwrap(), expected);
    }

    /// The overlay journal's law (merkle-spec §6.1): from its mark, it names
    /// the paths the overlay wrote, each with the leaf it wrote — across a
    /// leaf set, a birth, a remove and a membership overlay. A leaf an
    /// observation moves is not named.
    #[test]
    fn the_overlay_journal_names_every_leaf_the_overlay_moved() {
        use std::path::{Path, PathBuf};
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
            ("drafts/y.md", b"# Y\n".as_slice()),
            ("notes/b.md", b"# B\n".as_slice()),
            ("notes/c.md", b"# C\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        assert!(cache.overlay_moves().is_none(), "no mark, no journal");
        cache.mark_overlay_moves();
        assert!(
            cache.overlay_moves().is_none(),
            "no observation has landed: there is no root to mark"
        );
        let at_mark = cache.root(&root).unwrap();
        cache.mark_overlay_moves();
        let before = cache.leaf_digests();
        assert_eq!(
            cache
                .overlay_moves()
                .map(|moves| (moves.since, moves.moved)),
            Some((at_mark.clone(), std::collections::BTreeMap::new()))
        );
        // An observation that moves no leaf leaves the journal standing.
        cache.root(&root).unwrap();
        assert!(cache.overlay_moves().is_some());

        let config = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        cache
            .overlay_leaf(Path::new("a.md"), model::leaf_digest(b"# A2\n"))
            .unwrap();
        cache
            .overlay_leaf(Path::new("notes/new.md"), model::leaf_digest(b"# New\n"))
            .unwrap();
        cache.overlay_remove(Path::new("notes/c.md")).unwrap();
        cache
            .overlay_leaf(
                Path::new("meridian/domain.md"),
                model::leaf_digest(config.as_bytes()),
            )
            .unwrap();
        cache
            .overlay_membership(super::domain::Scope::markdown(config))
            .unwrap();
        // An overlay that changes nothing names nothing.
        assert!(
            !cache
                .overlay_leaf(Path::new("notes/b.md"), model::leaf_digest(b"# B\n"))
                .unwrap()
        );

        let moves = cache.overlay_moves().expect("the journal stands");
        assert_eq!(moves.since, at_mark);
        let after = cache.leaf_digests();
        let differing: Vec<PathBuf> = before
            .keys()
            .chain(after.keys())
            .filter(|rel| before.get(*rel) != after.get(*rel))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(
            moves.moved.keys().cloned().collect::<Vec<_>>(),
            differing,
            "the journal names the movers and nothing else here"
        );
        assert_eq!(differing.len(), 6, "{differing:?}");
        for (rel, leaf) in &moves.moved {
            assert_eq!(*leaf, after.get(rel).copied(), "{}", rel.display());
        }

        // A mark starts over at the current root.
        cache.mark_overlay_moves();
        let restarted = cache.overlay_moves().expect("a fresh journal");
        assert_eq!(restarted.since, cache.overlay_root().unwrap());
        assert!(restarted.moved.is_empty());

        // An observation that moves a leaf is not the overlay's move.
        fs::write(root.0.join("notes/b.md"), b"# B, by someone else\n").unwrap();
        assert_ne!(cache.root(&root).unwrap(), restarted.since);
        assert_eq!(cache.overlay_moves(), Some(restarted));
    }

    /// A member the feed saw unlinked, then excluded by the commit's own
    /// config write, leaves the chain by that write, so the follow step's
    /// movers name it: a baseline must hold the leaves its root folds.
    #[test]
    fn a_config_write_names_an_unlinked_member_it_excludes() {
        use std::path::Path;
        let config = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        cache.mark_overlay_moves();
        cache.absorb_remove(Path::new("drafts/x.md")).unwrap();
        cache
            .overlay_leaf(
                Path::new("meridian/domain.md"),
                model::leaf_digest(config.as_bytes()),
            )
            .unwrap();
        cache
            .overlay_membership(super::domain::Scope::markdown(config))
            .unwrap();
        let moves = cache.overlay_moves().unwrap();
        assert_eq!(moves.root, cache.overlay_root().unwrap());
        assert_eq!(moves.moved.get(Path::new("drafts/x.md")), Some(&None));
    }

    /// An outside config edit widens the domain after the mark, and the commit
    /// writes a path only the wider one admits: the chain, still under the
    /// mark's domain, folds without it.
    #[test]
    fn the_chain_folds_under_the_domain_at_the_mark() {
        use std::path::Path;
        let config = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("meridian/domain.md", config.as_bytes()),
        ]);
        let mut cache = DomainCache::new();
        let at_mark = cache.root(&root).unwrap();
        cache.mark_overlay_moves();
        fs::write(root.0.join("meridian/domain.md"), b"# Domain\n").unwrap();
        cache.root(&root).unwrap();
        cache
            .overlay_leaf(Path::new("drafts/new.md"), model::leaf_digest(b"# New\n"))
            .unwrap();
        assert!(
            cache
                .leaf_digests()
                .contains_key(Path::new("drafts/new.md"))
        );
        assert_eq!(cache.chain_root().unwrap(), at_mark);
    }

    /// Between doors the journal holds the members that differ from the mark:
    /// a path outside the domain and a birth unlinked again leave no entry.
    #[test]
    fn the_journal_keeps_only_what_differs_from_the_mark() {
        use std::path::Path;
        let config = "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("meridian/domain.md", config.as_bytes()),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        cache.mark_overlay_moves();
        let held = |cache: &DomainCache| cache.overlay_journal.as_ref().unwrap().moved.len();
        let leaf = model::leaf_digest(b"# Outside\n");

        cache.absorb_leaf(Path::new("drafts/x.md"), leaf).unwrap();
        assert_eq!(held(&cache), 0, "not a member");
        cache.absorb_leaf(Path::new("born.md"), leaf).unwrap();
        cache.absorb_leaf(Path::new("a.md"), leaf).unwrap();
        assert_eq!(held(&cache), 2);
        cache.absorb_remove(Path::new("born.md")).unwrap();
        cache
            .absorb_leaf(Path::new("a.md"), model::leaf_digest(b"# A\n"))
            .unwrap();
        assert_eq!(held(&cache), 0, "back at the mark");
    }

    /// The chain root ([`DomainCache::chain_root`]) is the fold of a tree
    /// that holds the leaves at the mark and the overlay's own writes, and
    /// nothing the feed or an observation moved since — a workspace holding
    /// exactly those files is the oracle.
    #[test]
    fn the_chain_root_folds_the_overlay_own_leaves_alone() {
        use std::path::Path;
        let leaf = |bytes: &[u8]| model::leaf_digest(bytes);
        let oracle = |files: &[(&str, &[u8])]| {
            let (_tmp, root) = workspace(files);
            DomainCache::new().root(&root).unwrap()
        };
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("gone/x.md", b"# X\n".as_slice()),
            ("notes/b.md", b"# B\n".as_slice()),
            ("notes/c.md", b"# C\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        cache.mark_overlay_moves();

        // The feed: an edit, a birth in a new directory, a directory's last
        // member unlinked. None of it is on the chain.
        cache
            .absorb_leaf(Path::new("notes/b.md"), leaf(b"# B, outside\n"))
            .unwrap();
        cache
            .absorb_leaf(Path::new("new/n.md"), leaf(b"# N, outside\n"))
            .unwrap();
        cache.absorb_remove(Path::new("gone/x.md")).unwrap();
        let at_mark = cache.overlay_moves().unwrap();
        assert_eq!(at_mark.root, at_mark.since);
        assert!(at_mark.moved.is_empty());

        // The commit: `a.md`, whose bytes the feed delivered before the
        // overlay, and a remove. A later outside rewrite of `a.md` is not
        // the commit's leaf.
        cache
            .absorb_leaf(Path::new("a.md"), leaf(b"# A2\n"))
            .unwrap();
        cache
            .overlay_leaf(Path::new("a.md"), leaf(b"# A2\n"))
            .unwrap();
        cache.overlay_remove(Path::new("notes/c.md")).unwrap();
        cache
            .absorb_leaf(Path::new("a.md"), leaf(b"# A3, outside\n"))
            .unwrap();
        let memo = cache.overlay_root().unwrap();
        let leaves = cache.leaf_digests();
        let committed = oracle(&[
            ("a.md", b"# A2\n"),
            ("gone/x.md", b"# X\n"),
            ("notes/b.md", b"# B\n"),
        ]);
        assert_eq!(cache.chain_root().unwrap(), committed);
        let moves = cache.overlay_moves().unwrap();
        assert_eq!(
            (moves.since, moves.root),
            (at_mark.since, committed.clone())
        );
        assert_eq!(
            moves.moved.into_iter().collect::<Vec<_>>(),
            [
                ("a.md".into(), Some(leaf(b"# A2\n"))),
                ("notes/c.md".into(), None)
            ]
        );
        // Reading the chain leaves the memo and its fold as they were.
        assert_eq!(cache.leaf_digests(), leaves);
        assert_eq!(
            model::RootVersion::law2(cache.scope_seen.as_ref().unwrap().domain.version())
                .token(cache.law2_fingerprint()),
            memo
        );

        // The next commit under the same hold chains onto the first, past
        // the same outside changes and an observation's. Its config write
        // drops `drafts/` from the chain and the memo alike.
        cache.advance_overlay_mark();
        let next = cache.overlay_moves().unwrap();
        assert_eq!((next.since, next.root), (committed.clone(), committed));
        assert!(next.moved.is_empty());
        fs::create_dir_all(root.0.join("drafts")).unwrap();
        fs::write(root.0.join("drafts/d.md"), b"# D, outside\n").unwrap();
        cache.root(&root).unwrap();
        let config = b"---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n";
        cache
            .overlay_leaf(Path::new("meridian/domain.md"), leaf(config))
            .unwrap();
        cache
            .overlay_membership(super::domain::Scope::markdown(
                std::str::from_utf8(config).unwrap(),
            ))
            .unwrap();
        assert_eq!(
            cache.chain_root().unwrap(),
            oracle(&[
                ("a.md", b"# A2\n"),
                ("gone/x.md", b"# X\n"),
                ("meridian/domain.md", config),
                ("notes/b.md", b"# B\n"),
            ])
        );
    }
}

#[cfg(test)]
mod watcher_moved_tests {
    //! [`Watcher::diff_moved`] against its oracle, [`Watcher::diff_leaves`].

    use super::{Watcher, WorkspaceRoot};
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    /// A member set over a small path alphabet: path index to content byte.
    fn members() -> impl Strategy<Value = BTreeMap<u8, u8>> {
        prop::collection::btree_map(0u8..12, 0u8..4, 0..12)
    }

    fn path(index: u8) -> String {
        format!("d{}/f{index}.md", index % 3)
    }

    proptest! {
        /// Naming every path whose leaf differs from the baseline — and any
        /// others, moved or not, member or not — gives exactly the diff the
        /// whole leaf view gives.
        #[test]
        fn the_named_movers_diff_as_the_whole_leaf_view_does(
            baseline in members(),
            now in members(),
            also_named in prop::collection::btree_set(0u8..14, 0..6),
        ) {
            let mut watcher = Watcher::new(WorkspaceRoot(std::path::PathBuf::from("/unread")));
            let prepared = watcher
                .prepare_snapshot(baseline.iter().map(|(i, b)| (path(*i), vec![*b])).collect())
                .unwrap();
            let _ = watcher.replace(prepared);
            let leaves: BTreeMap<String, [u8; 32]> = now
                .iter()
                .map(|(i, b)| (path(*i), model::leaf_digest(&[*b])))
                .collect();
            let moved: BTreeMap<String, Option<[u8; 32]>> = (0u8..14)
                .filter(|i| baseline.get(i) != now.get(i) || also_named.contains(i))
                .map(|i| (path(i), leaves.get(&path(i)).copied()))
                .collect();
            prop_assert_eq!(watcher.diff_moved(&moved), watcher.diff_leaves(&leaves));
        }
    }
}

#[cfg(test)]
mod domain_cache_parallel_tests {
    //! Fuse-authored gates over the arm-A-derived parallel mechanism
    //! (`wave1/wall-clock-e33b553a` commits `f84c1912` + `c0d0c8ba`,
    //! re-derived onto this memo walk). arm-A shipped the mechanism with
    //! measurements and zero tests, so nothing could be transplanted: these
    //! gates assert the claims the port rests on — bit-identical folds, exact
    //! counters at fan-out width, and refusals that survive the fan-out —
    //! rather than inheriting them.

    use super::{DomainCache, WorkspaceRoot, domain_snapshot};
    use std::fs;

    fn write(root: &std::path::Path, rel: &str, contents: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, contents).unwrap();
    }

    /// A tree wide enough to put work on every worker: 3 top-level dirs × 4
    /// subdirs × 3 files, plus a dot-dir and a pruned dir that must never be
    /// scanned. The serial walk's own guarantees, asserted at fan-out width:
    /// the memo root equals the byte-derived root cold and warm, the listing
    /// count is exact (no directory scanned twice, none skipped), and a grown
    /// directory costs exactly one re-enumeration.
    #[test]
    fn parallel_walk_is_bit_identical_at_fan_out_width() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        write(root_path, "top.md", "# Top\n");
        for a in 0..3 {
            for b in 0..4 {
                for f in 0..3 {
                    write(
                        root_path,
                        &format!("d{a}/s{b}/f{f}.md"),
                        &format!("# {a}-{b}-{f}\n"),
                    );
                }
            }
        }
        write(root_path, ".hidden/x.md", "outside the domain\n");
        write(root_path, "assets/skip.md", "pruned\n");
        write(
            root_path,
            "mdfs_config.yaml",
            "version: 1\nignore:\n  - \"assets/**\"\n",
        );
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());

        let mut cache = DomainCache::new();
        let cold = cache.root(&root).unwrap();
        assert_eq!(
            cold,
            domain_snapshot(&root).unwrap().1,
            "cold parallel walk agrees with the byte-derived root"
        );
        // Scanned: root + d0..d2 + 12 subdirs = 16. The dot-dir and the
        // pruned dir are never entered, so they must not count.
        assert_eq!(
            cache.listings(),
            16,
            "every directory enumerated exactly once"
        );

        let warm = cache.root(&root).unwrap();
        assert_eq!(warm, cold, "warm parallel walk returns the same root");
        assert_eq!(
            cache.listings(),
            16,
            "an unchanged tree re-enumerates nothing"
        );

        std::thread::sleep(std::time::Duration::from_millis(10));
        write(root_path, "d1/s2/new.md", "# New\n");
        let grown = cache.root(&root).unwrap();
        assert_eq!(
            grown,
            domain_snapshot(&root).unwrap().1,
            "the grown tree still agrees with the byte-derived root"
        );
        assert_eq!(
            cache.listings(),
            17,
            "exactly one directory re-enumerated — the one that grew"
        );
    }

    /// A tree whose collection order can never equal its sorted order — a
    /// subdirectory's file sorts BETWEEN its parent's own files, and the walk
    /// always collects the parent's files before the subdirectory is scanned.
    /// Any ordering leak from the parallel walk into the fold therefore
    /// changes the root and reddens this equality; it cannot pass by luck.
    #[test]
    fn collection_order_is_invisible_to_the_fold() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        // Sorted: a/b/x.md < a/m.md — but a/m.md is collected first.
        write(root_path, "a/m.md", "# M\n");
        write(root_path, "a/b/x.md", "# X\n");
        write(root_path, "z/a.md", "# ZA\n");
        write(root_path, "z/y/q.md", "# Q\n");
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());

        let mut cache = DomainCache::new();
        assert_eq!(
            cache.root(&root).unwrap(),
            domain_snapshot(&root).unwrap().1,
            "collect order must be invisible to the fold"
        );
    }

    /// A subdirectory that cannot be scanned refuses the whole sweep — the
    /// first-error law survives the fan-out — and the refusal clears when the
    /// directory does.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_refuses_the_parallel_sweep() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        write(root_path, "ok/a.md", "# A\n");
        write(root_path, "sealed/b.md", "# B\n");
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());

        let sealed = root.0.join("sealed");
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
        let mut cache = DomainCache::new();
        let refused = cache.root(&root);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            refused.is_err(),
            "an unscannable directory refuses the pass"
        );

        assert_eq!(
            cache.root(&root).unwrap(),
            domain_snapshot(&root).unwrap().1,
            "the pass recovers once the directory does"
        );
    }

    /// The chunked stat pass returns byte-identical rows to the serial loop —
    /// same members, same order, same identities — over a fixture with
    /// distinct per-member metadata, so a chunking or merge-order break
    /// cannot cancel out.
    #[test]
    fn chunked_stat_pass_matches_the_serial_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        for i in 0..40 {
            write(
                root_path,
                &format!("m{i:02}.md"),
                &format!("# {}\n", "x".repeat(i + 1)),
            );
        }
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());
        let domain = super::domain::Domain::load(&root).unwrap();
        let rels = super::hash_domain(&root, &domain).unwrap();

        let serial = super::member_identities(&root.0, &rels, usize::MAX).unwrap();
        let parallel = super::member_identities(&root.0, &rels, 0).unwrap();
        assert_eq!(serial, parallel, "rows must be bit-identical, in order");
    }

    /// Every identity the sweep reports is the member's own `lstat` key, on
    /// a tree whose path order parts a directory's files with the subtrees
    /// of its subdirectories: `a/1.md`, `a/b/…`, `a/c.md`, `a/d/…`, `a/e.md`.
    /// On macOS the keys come from one bulk listing per directory, kept while
    /// the sweep is below it, so a listing handed to the wrong member or
    /// dropped early shows here.
    #[test]
    fn swept_identities_are_each_members_own_lstat_key() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        for (i, rel) in [
            "top.md",
            "a/1.md",
            "a/b/x.md",
            "a/b/deep/y.md",
            "a/c.md",
            "a/d/z.md",
            "a/e.md",
            "f/only.md",
            "zz.md",
        ]
        .iter()
        .enumerate()
        {
            write(root_path, rel, &"x".repeat(i + 1));
        }
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());
        let domain = super::domain::Domain::load(&root).unwrap();
        let rels = super::hash_domain(&root, &domain).unwrap();
        assert_eq!(rels.len(), 9);

        for floor in [usize::MAX, 0] {
            for (rel, key) in super::member_identities(&root.0, &rels, floor).unwrap() {
                assert_eq!(
                    Some(key),
                    super::StatKey::of_path(&root.0.join(&rel)).unwrap(),
                    "{rel:?} at floor {floor}"
                );
            }
        }
    }

    /// With TWO members vanished, the refusal names the sorted-FIRST one on
    /// both the serial and the chunked path: the merge walks chunks in spawn
    /// order, so the member named never depends on which worker finished
    /// first.
    #[test]
    fn the_chunked_refusal_names_the_sorted_first_vanished_member() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path();
        for i in 0..50 {
            write(root_path, &format!("m{i:02}.md"), "# M\n");
        }
        let root = WorkspaceRoot(fs::canonicalize(root_path).unwrap());
        let domain = super::domain::Domain::load(&root).unwrap();
        let rels = super::hash_domain(&root, &domain).unwrap();

        fs::remove_file(root.0.join("m10.md")).unwrap();
        fs::remove_file(root.0.join("m40.md")).unwrap();

        for floor in [usize::MAX, 0] {
            let err = super::member_identities(&root.0, &rels, floor).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("m10.md"),
                "the sorted-first vanished member is named (floor {floor}): {msg}"
            );
            assert!(
                !msg.contains("m40.md"),
                "the later vanished member is never named (floor {floor}): {msg}"
            );
        }
    }
}

/// The moments inside one observation another writer can land in, which the
/// tests stand at.
#[cfg(test)]
mod pass_moment {
    use std::cell::RefCell;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Moment {
        /// The walk named the members; none is statted yet.
        Walked,
        /// Every member is statted; no mover is read yet.
        Identified,
    }

    type Hook = Box<dyn FnMut(Moment)>;
    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn reached(moment: Moment) {
        HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(moment);
            }
        });
    }

    /// Run `body` with `hook` standing at every moment on this thread.
    pub(super) fn with<T>(hook: impl FnMut(Moment) + 'static, body: impl FnOnce() -> T) -> T {
        HOOK.set(Some(Box::new(hook)));
        let out = body();
        HOOK.set(None);
        out
    }
}

#[cfg(test)]
mod observe_moving_tests {
    //! [`super::ObserveLaw::Moving`]: a page another writer removes or moves
    //! while a pass is reading the corpus is a page that left.

    use super::pass_moment::{self, Moment};
    use super::{DirMemo, DomainCache, WorkspaceRoot, listing, stable};
    use std::path::{Path, PathBuf};

    fn corpus() -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        for rel in ["a.md", "b/gone.md", "b/kept.md", "c/moves.md"] {
            let abs = tmp.path().join(rel);
            std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
            std::fs::write(abs, format!("# {rel}\n")).unwrap();
        }
        let root = WorkspaceRoot(std::fs::canonicalize(tmp.path()).unwrap());
        (tmp, root)
    }

    /// Remove `b/gone.md` and rename `c` away at `when`, once.
    fn leave_at(root: &WorkspaceRoot, when: Moment) -> impl FnMut(Moment) + 'static {
        let root = root.0.clone();
        let mut done = false;
        move |moment| {
            if moment == when && !std::mem::replace(&mut done, true) {
                std::fs::remove_file(root.join("b/gone.md")).unwrap();
                std::fs::rename(root.join("c"), root.join("d")).unwrap();
            }
        }
    }

    fn members(cache: &DomainCache) -> Vec<PathBuf> {
        cache.leaf_digests().keys().cloned().collect()
    }

    #[test]
    fn a_member_that_leaves_during_the_pass_is_one_that_left() {
        for warm in [false, true] {
            for when in [Moment::Walked, Moment::Identified] {
                let (_tmp, root) = corpus();
                let mut cache = DomainCache::new();
                if warm {
                    cache.root(&root).unwrap();
                    std::fs::write(root.0.join("b/gone.md"), "# edited\n").unwrap();
                    std::fs::write(root.0.join("c/moves.md"), "# edited\n").unwrap();
                }
                pass_moment::with(leave_at(&root, when), || cache.moving_root(&root)).unwrap();
                let kept = [PathBuf::from("a.md"), PathBuf::from("b/kept.md")];
                assert_eq!(members(&cache), kept, "warm {warm}, {when:?}");

                // The next pass finds what moved, and folds what a cold one does.
                let next = cache.moving_root(&root).unwrap();
                assert_eq!(next, DomainCache::new().root(&root).unwrap());
            }
        }
    }

    /// The other passes keep their refusal, naming the member.
    #[test]
    fn a_plain_pass_still_refuses_a_vanished_member() {
        for when in [Moment::Walked, Moment::Identified] {
            let (_tmp, root) = corpus();
            let err = pass_moment::with(leave_at(&root, when), || DomainCache::new().root(&root))
                .unwrap_err();
            assert!(err.to_string().contains("b/gone.md"), "{err}");
        }
    }

    /// A directory gone between its parent's listing and its own scan.
    #[test]
    fn a_directory_that_leaves_during_the_walk_is_one_that_left() {
        for posture in [listing::Posture::Strict, listing::Posture::Moving] {
            let (_tmp, root) = corpus();
            let none = DirMemo::new();
            let prior = listing::Prior::of(&none, stable::TrustCtx::untrusted());
            let scan = listing::scan_tree(&prior, &root.0, posture, |rel, entries| {
                if rel == Path::new("") {
                    std::fs::remove_dir_all(root.0.join("b")).unwrap();
                }
                let dirs = entries.iter().filter(|e| e.is_dir);
                ((), dirs.map(|e| rel.join(&e.name)).collect())
            })
            .unwrap();
            let strict = posture == listing::Posture::Strict;
            assert_eq!(scan.err.is_some(), strict);
            let listed = |dir| scan.dirs.iter().any(|(rel, _)| rel == Path::new(dir));
            assert!(!listed("b"));
            assert!(strict || listed("c"));
        }
    }
}

#[cfg(test)]
mod observe_parallel_read_tests {
    //! The mover reads inside `DomainCache::observe` fan out across members;
    //! the serial loop below the floor is the oracle. Same leaves, same
    //! counters, same first refusal — parallelism moves wall time only.

    use super::{
        DomainCache, Mover, ObserveLaw, ObserveRefusal, PARALLEL_READ_FLOOR, WorkspaceRoot, domain,
        read_movers, stable,
    };
    use std::path::PathBuf;

    const SERIAL: usize = usize::MAX;

    fn write(root: &std::path::Path, rel: &str, contents: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, contents).unwrap();
    }

    /// `(key, digest, recorded?)` per member — the watermark VALUE differs
    /// between two passes by construction, whether one was recorded does not.
    fn rows(cache: &DomainCache) -> Vec<(PathBuf, super::StatKey, [u8; 32], bool)> {
        cache
            .leaves
            .iter()
            .map(|(rel, e)| (rel.clone(), e.key, e.digest, e.seen.is_some()))
            .collect()
    }

    fn counters(cache: &DomainCache) -> [u64; 5] {
        [
            cache.leaves_read(),
            cache.watermark_rereads(),
            cache.suspect_reads(),
            cache.fenced_reads(),
            cache.member_stats(),
        ]
    }

    /// A cold pass (every member a mover) and a pass over a mover set wider
    /// than the floor: the fan-out yields the serial oracle's rows, leaves
    /// and counters exactly.
    #[test]
    fn parallel_mover_reads_match_the_serial_oracle() {
        let tmp = tempfile::tempdir().unwrap();
        let n = 2 * PARALLEL_READ_FLOOR + 3;
        for i in 0..n {
            write(
                tmp.path(),
                &format!("d{}/m{i:03}.md", i % 5),
                &format!("# {i}\n"),
            );
        }
        let root = WorkspaceRoot(std::fs::canonicalize(tmp.path()).unwrap());
        let law = ObserveLaw::Plain;
        let mut serial = DomainCache::new();
        let mut fanned = DomainCache::new();
        // Settle the stamps past a ms-class quantum: no row is racily clean.
        std::thread::sleep(std::time::Duration::from_millis(30));

        let domain = domain::Scope::load(&root).unwrap();
        let oracle = serial
            .observe_with(&root, &domain, law, SERIAL)
            .ok()
            .unwrap();
        let got = fanned
            .observe_with(&root, &domain, law, PARALLEL_READ_FLOOR)
            .ok()
            .unwrap();
        assert_eq!(got.0, oracle.0, "cold: same rows");
        assert_eq!(rows(&fanned), rows(&serial), "cold: same leaves");
        assert_eq!(counters(&fanned), counters(&serial), "cold: same counters");
        assert_eq!(
            fanned.leaves_read(),
            n as u64,
            "cold: every member read once"
        );

        // A mover set past the floor on the warm memo.
        for i in 0..=PARALLEL_READ_FLOOR {
            write(
                tmp.path(),
                &format!("d{}/m{i:03}.md", i % 5),
                &format!("# {i} moved\n"),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        let oracle = serial
            .observe_with(&root, &domain, law, SERIAL)
            .ok()
            .unwrap();
        let got = fanned
            .observe_with(&root, &domain, law, PARALLEL_READ_FLOOR)
            .ok()
            .unwrap();
        assert_eq!(got.0, oracle.0, "warm: same rows");
        assert_eq!(rows(&fanned), rows(&serial), "warm: same leaves");
        assert_eq!(counters(&fanned), counters(&serial), "warm: same counters");
        assert_eq!(
            fanned.leaves_read(),
            (n + PARALLEL_READ_FLOOR + 1) as u64,
            "warm: exactly the movers were read"
        );
    }

    /// Two members missing at read time, in different chunks: both arms read
    /// the same clean prefix and name the same — first, in sorted order —
    /// member.
    #[test]
    fn the_first_refusal_matches_the_serial_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let n = 2 * PARALLEL_READ_FLOOR;
        let mut movers = Vec::new();
        for i in 0..n {
            let rel = format!("m{i:03}.md");
            if i != 10 && i != n - 5 {
                write(tmp.path(), &rel, "# m\n");
            }
            movers.push(Mover {
                rel: PathBuf::from(rel),
                key_matched: false,
            });
        }
        let root = WorkspaceRoot(std::fs::canonicalize(tmp.path()).unwrap());
        let feed = stable::FeedGen::default();
        let refusal = |floor| {
            let (reads, refusal) = read_movers(&root, &movers, ObserveLaw::Plain, &feed, floor);
            let Some(ObserveRefusal::Io(e)) = refusal else {
                panic!("a missing member refuses");
            };
            (reads.len(), e.to_string())
        };
        let oracle = refusal(SERIAL);
        assert_eq!(
            oracle.0, 10,
            "the serial loop stops at the first missing member"
        );
        assert!(oracle.1.contains("m010.md"), "{}", oracle.1);
        assert_eq!(refusal(PARALLEL_READ_FLOOR), oracle);
    }
}

#[cfg(test)]
mod read_digest_parallel_tests {
    //! Gates for the BYTE half of the git-class pass
    //! ([`super::read_and_digest_members`]) — production concurrency on the
    //! commit path (the fold every splice pays 3×), so serial parity, refusal
    //! order, and the floor boundary are asserted rather than inherited from
    //! the construction argument. The stat half's gates directly above are
    //! the template; these hold the same claims where the bytes are.

    use super::{PARALLEL_READ_FLOOR, WorkspaceRoot, read_and_digest_members};
    use std::fs;
    use std::path::PathBuf;

    fn corpus(n: usize) -> (tempfile::TempDir, WorkspaceRoot, Vec<PathBuf>) {
        let tmp = tempfile::tempdir().unwrap();
        let mut rels = Vec::with_capacity(n);
        for i in 0..n {
            let rel = PathBuf::from(format!("m{i:04}.md"));
            fs::write(
                tmp.path().join(&rel),
                format!("# {i}\n\n{}\n", "x".repeat(i % 97)),
            )
            .unwrap();
            rels.push(rel);
        }
        let root = WorkspaceRoot(fs::canonicalize(tmp.path()).unwrap());
        (tmp, root, rels)
    }

    /// Serial parity: the parallel sweep's rows are bit-identical to the
    /// serial path's, in member order — bytes and digests both. The member
    /// count is deliberately not a multiple of any worker count, so a chunk
    /// boundary sits mid-list.
    #[test]
    fn the_parallel_sweep_matches_the_serial_rows_exactly() {
        let (_tmp, root, rels) = corpus(97);
        let serial = read_and_digest_members(&root, &rels, usize::MAX).unwrap();
        let parallel = read_and_digest_members(&root, &rels, 0).unwrap();
        assert_eq!(
            serial, parallel,
            "rows must be bit-identical, in member order"
        );
    }

    /// With TWO members unreadable, the refusal names the FIRST one in member
    /// order on both paths: each chunk stops at its own first refusal and the
    /// merge walks chunks in spawn order, so the member named never depends
    /// on which worker finished first.
    #[test]
    fn the_first_refusal_in_member_order_wins() {
        let (_tmp, root, mut rels) = corpus(96);
        // Missing members refuse at fs::read — one early, one late, in
        // different chunks at every worker count.
        rels.insert(20, PathBuf::from("gone-early.md"));
        rels.push(PathBuf::from("gone-late.md"));

        for floor in [usize::MAX, 0] {
            let err = read_and_digest_members(&root, &rels, floor).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("gone-early.md"),
                "the first unreadable member is named (floor {floor}): {msg}"
            );
            assert!(
                !msg.contains("gone-late.md"),
                "the later unreadable member is never named (floor {floor}): {msg}"
            );
        }
    }

    /// The floor boundary: `len == floor` engages the parallel path,
    /// `len < floor` stays serial, and the rows are identical either side —
    /// the boundary is a scheduling fact, never a content fact.
    #[test]
    fn the_floor_boundary_changes_nothing_about_the_rows() {
        let (_tmp, root, rels) = corpus(PARALLEL_READ_FLOOR);
        let reference = read_and_digest_members(&root, &rels, usize::MAX).unwrap();

        let at_floor = read_and_digest_members(&root, &rels, PARALLEL_READ_FLOOR).unwrap();
        assert_eq!(at_floor, reference, "len == floor: parallel, same rows");

        let below = &rels[..PARALLEL_READ_FLOOR - 1];
        let serial_below = read_and_digest_members(&root, below, PARALLEL_READ_FLOOR).unwrap();
        assert_eq!(
            serial_below,
            reference[..PARALLEL_READ_FLOOR - 1],
            "len < floor: serial, the same leading rows"
        );
    }
}

#[cfg(test)]
mod update_corpus_parallel_tests {
    //! Gates for [`super::update_corpus`]'s parallel mover load
    //! ([`super::load_movers`]): the pass run through the floor knob on both
    //! arms over one disk state, with every degrade shape among the movers,
    //! must return the same product and the same refusal.

    use super::{
        CorpusPrior, CorpusUpdate, LeafMove, WorkspaceRoot, build_corpus, corpus_member_error,
        domain_snapshot_with_leaves, leaf_delta, update_corpus_at,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn member(i: usize) -> String {
        format!("d{}/m{i:04}.md", i % 3)
    }

    fn workspace(n: usize) -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        for d in 0..3 {
            fs::create_dir(tmp.path().join(format!("d{d}"))).unwrap();
        }
        for i in 0..n {
            fs::write(tmp.path().join(member(i)), format!("# Note {i}\n\nv1\n")).unwrap();
        }
        let root = WorkspaceRoot(fs::canonicalize(tmp.path()).unwrap());
        (tmp, root)
    }

    /// One pass at `floor`, with the order `publish` saw the movers in.
    fn pass(
        root: &WorkspaceRoot,
        prior: &CorpusPrior<'_>,
        moves: &[LeafMove],
        fresh_root: &model::MerkleRoot,
        floor: usize,
    ) -> io::Result<(CorpusUpdate, Vec<String>)> {
        let mut published = Vec::new();
        let update = update_corpus_at(root, prior, moves, Some(fresh_root), floor, |rel, doc| {
            published.push(rel.to_owned());
            Ok(Arc::new(doc))
        })?;
        Ok((update, published))
    }

    /// 38 movers — edits, additions, a removal, a non-UTF-8 body, a mover
    /// that vanishes after the leaf pass and one whose bytes move again after
    /// it — and a 39th with a non-UTF-8 name where the filesystem stores one,
    /// give the same pass on both arms, field by field.
    #[test]
    fn the_parallel_load_returns_the_one_at_a_time_pass() {
        let (_tmp, root) = workspace(48);
        let (files, prior_leaves, _) = domain_snapshot_with_leaves(&root).unwrap();
        let (index, prior_docs, prior_unserved) = build_corpus(files);
        let index = Arc::new(index);
        let prior = CorpusPrior {
            docs: &prior_docs,
            unserved: &prior_unserved,
            leaves: &prior_leaves,
            index: Some(&index),
        };

        // The change the leaf pass plans: 36 edits (one re-aliased, one to a
        // non-UTF-8 body), one removal, two additions.
        for i in 0..36 {
            fs::write(root.0.join(member(i)), format!("# Note {i}\n\nv2\n")).unwrap();
        }
        fs::write(
            root.0.join(member(3)),
            "---\naliases: [third]\n---\n# Note 3\n",
        )
        .unwrap();
        fs::write(root.0.join(member(7)), [0xff, 0xfe, 0x01]).unwrap();
        fs::remove_file(root.0.join(member(40))).unwrap();
        fs::write(root.0.join("d0/added.md"), "# Added\n").unwrap();
        let odd_name = Path::new(std::ffi::OsStr::from_bytes(b"d1/odd-\xff.md"));
        let odd_stored = fs::write(root.0.join(odd_name), "# Odd name\n").is_ok();
        let (_, fresh_leaves, fresh_root) = domain_snapshot_with_leaves(&root).unwrap();
        let moves = leaf_delta(&prior_leaves, fresh_leaves.iter().map(|(rel, d)| (rel, *d)));
        assert_eq!(moves.len(), 38 + usize::from(odd_stored));

        // After the leaf pass: one mover vanishes, one moves again.
        fs::remove_file(root.0.join(member(11))).unwrap();
        fs::write(root.0.join(member(19)), "# Note 19\n\nv3\n").unwrap();

        let (serial, serial_published) =
            pass(&root, &prior, &moves, &fresh_root, usize::MAX).unwrap();
        let (parallel, parallel_published) = pass(&root, &prior, &moves, &fresh_root, 0).unwrap();

        // The degrade shapes are in the product, so the comparison below is
        // over them and not over plain edits alone.
        assert!(serial.unserved[&member(7)].contains("is not UTF-8"));
        assert!(!serial.docs.contains_key(&member(11)), "vanished mover");
        assert!(!serial.leaves.contains_key(Path::new(&member(11))));
        assert!(!serial.docs.contains_key(&member(40)), "removed member");
        assert_eq!(*serial.docs[&member(19)].raw, "# Note 19\n\nv3\n");
        assert_eq!(serial.leaves.contains_key(odd_name), odd_stored);
        assert_ne!(serial.root, fresh_root, "the built set diverged");
        assert_eq!(
            serial.index.resolve_linkpath("third", "d0/added.md"),
            Some(member(3))
        );
        assert_eq!(
            serial.parsed, 35,
            "34 edits still present and UTF-8, one addition"
        );

        assert_eq!(parallel_published, serial_published, "publish order");
        assert_eq!(parallel.unserved, serial.unserved);
        assert_eq!(parallel.leaves, serial.leaves);
        assert_eq!(parallel.root, serial.root);
        assert_eq!(parallel.parsed, serial.parsed);
        assert_eq!(parallel.indexed, serial.indexed);
        assert_eq!(parallel.index, serial.index);
        assert_eq!(
            parallel.docs.keys().collect::<Vec<_>>(),
            serial.docs.keys().collect::<Vec<_>>()
        );
        for (rel, doc) in &serial.docs {
            let other = &parallel.docs[rel];
            assert_eq!(other.raw, doc.raw, "{rel} raw");
            assert_eq!(
                format!("{:?}", other.root),
                format!("{:?}", doc.root),
                "{rel} tree"
            );
        }
    }

    /// With two movers unreadable, both arms refuse the pass naming the
    /// first one in mover order.
    #[test]
    fn the_first_unreadable_mover_in_order_refuses_both_arms() {
        let (_tmp, root) = workspace(40);
        // A directory where the member was: the read fails with something
        // other than `NotFound`, for every user.
        for i in [5, 30] {
            fs::remove_file(root.0.join(member(i))).unwrap();
            fs::create_dir(root.0.join(member(i))).unwrap();
        }
        let moves: Vec<LeafMove> = (0..40)
            .map(|i| (PathBuf::from(member(i)), Some([0; 32])))
            .collect();
        let (docs, unserved, leaves) = (model::Docs::new(), BTreeMap::new(), model::Leaves::new());
        let prior = CorpusPrior {
            docs: &docs,
            unserved: &unserved,
            leaves: &leaves,
            index: None,
        };
        let fresh_root = super::served_root(&[], 0);
        for floor in [usize::MAX, 0] {
            let err = pass(&root, &prior, &moves, &fresh_root, floor).unwrap_err();
            let refused = corpus_member_error(&err).expect("a member refusal");
            assert_eq!(refused.member, member(5), "floor {floor}: {err}");
        }
    }
}

/// Design tests for [`workspace_relative`]: the one respell computation the
/// door teachings and the §2.1 receipt keys share.
#[cfg(test)]
mod workspace_relative_tests {
    use super::{WorkspaceRoot, workspace_relative};
    use std::fs;

    fn workspace() -> (tempfile::TempDir, WorkspaceRoot) {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        fs::write(tmp.path().join("a/b/page.md"), "# P\n").unwrap();
        let root = WorkspaceRoot(tmp.path().to_owned());
        (tmp, root)
    }

    #[test]
    fn every_inside_spelling_resolves_to_the_one_relative_form() {
        let (tmp, root) = workspace();
        let abs = tmp.path().join("a/b/page.md");
        for spelling in [
            "a/b/page.md".to_owned(),
            "./a/b/page.md".to_owned(),
            "a/../a/b/page.md".to_owned(),
            abs.to_str().unwrap().to_owned(),
        ] {
            assert_eq!(
                workspace_relative(&root, &spelling).as_deref(),
                Some("a/b/page.md"),
                "spelling {spelling:?}"
            );
        }
    }

    #[test]
    fn a_symlinked_spelling_collapses_onto_the_physical_page() {
        let (tmp, root) = workspace();
        std::os::unix::fs::symlink(tmp.path().join("a/b"), tmp.path().join("alias")).unwrap();
        assert_eq!(
            workspace_relative(&root, "alias/page.md").as_deref(),
            Some("a/b/page.md"),
            "two spellings of one file are one key"
        );
    }

    #[test]
    fn an_outside_path_has_no_spelling() {
        let (_tmp, root) = workspace();
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("evil.md");
        fs::write(&outside, "# E\n").unwrap();
        assert_eq!(workspace_relative(&root, outside.to_str().unwrap()), None);
        assert_eq!(workspace_relative(&root, "../evil.md"), None);
    }

    #[test]
    fn the_root_itself_is_no_page_spelling() {
        let (tmp, root) = workspace();
        assert_eq!(
            workspace_relative(&root, tmp.path().to_str().unwrap()),
            None
        );
        assert_eq!(workspace_relative(&root, "."), None);
    }

    #[test]
    fn a_missing_leaf_resolves_through_its_parent() {
        let (_tmp, root) = workspace();
        assert_eq!(
            workspace_relative(&root, "a/b/unborn.md").as_deref(),
            Some("a/b/unborn.md"),
            "a not-yet-born inside file still gets its spelling"
        );
    }
}

/// The §6.2 hermetic trust-close gates (card stable-read-protocol; codex
/// gate 17). These live INSIDE the crate because the row under test — a
/// leaf-memo entry whose `StatKey` equals the file's current identity while
/// its digest is stale — is the same-quantum in-place edit: constructible on
/// a 1–2 s-quantum backend by racing the clock, unconstructible
/// deterministically on a nanosecond one. The harness implants the row
/// directly; production records ride `observe` only.
#[cfg(test)]
mod stable_trust_tests {
    use std::path::{Path, PathBuf};

    use super::{DomainCache, LeafSeen, StatKey, WorkspaceRoot, stable};

    fn workspace(files: &[(&str, &[u8])]) -> (tempfile::TempDir, WorkspaceRoot) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (rel, bytes) in files {
            let abs = dir.path().join(rel);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).expect("mkdir");
            }
            std::fs::write(abs, bytes).expect("write fixture");
        }
        let root = WorkspaceRoot(dir.path().to_path_buf());
        (dir, root)
    }

    /// Implant the hermetic row: the file's CURRENT on-disk identity paired
    /// with a stale digest, recorded under `seen`. The resident tree folds
    /// the same digest, as it does for every row the memo records.
    fn implant(
        cache: &mut DomainCache,
        root: &WorkspaceRoot,
        rel: &str,
        stale: [u8; 32],
        seen: Option<stable::FsStamp>,
    ) {
        let key = StatKey::of_path(&root.0.join(rel))
            .expect("stat")
            .expect("fixture present");
        if cache.tree.set_leaf(Path::new(rel), stale) {
            cache.served = None;
        }
        cache.leaves.insert(
            PathBuf::from(rel),
            LeafSeen {
                key,
                digest: stale,
                seen,
            },
        );
    }

    /// Codex gate 17, both directions. The hermetic row's key compare PASSES
    /// by construction — what decides is the watermark law alone:
    ///
    /// - recorded inside its own racy window (`seen` == the file's mtime,
    ///   the same-quantum shape) ⇒ the member is re-read despite the
    ///   matching key, and the served root folds the DISK bytes;
    /// - recorded comfortably clear of the window (`seen` far ahead of the
    ///   stamps) ⇒ the memo serves, proving the re-read above was the
    ///   watermark's refusal and not an always-read.
    #[test]
    fn statkey_equality_alone_never_passes_the_watermark() {
        const OLD: &[u8] = b"# v1 body bytes\n";
        const NEW: &[u8] = b"# v2 body bytes\n"; // same size, in-place shape
        let (_tmp, root) = workspace(&[("x.md", NEW), ("other.md", b"bystander\n")]);
        let stale = model::leaf_digest(OLD);

        // Racy arm: the record watermark sits AT the file's own stamps —
        // exactly what a same-quantum record looks like. The key matches
        // the disk byte-for-byte; the watermark refuses anyway.
        let mut cache = DomainCache::new();
        cache.root(&root).expect("calibrate + baseline");
        let (_, _, _, mtime, _) = StatKey::of_path(&root.0.join("x.md"))
            .expect("stat")
            .expect("present")
            .raw_parts();
        implant(&mut cache, &root, "x.md", stale, Some(mtime));
        let rereads_before = cache.watermark_rereads();
        let served = cache.root(&root).expect("observe");
        let (_, disk) = super::domain_snapshot(&root).expect("snapshot");
        assert_eq!(served, disk, "the racy row must be re-read from disk");
        assert!(
            cache.watermark_rereads() > rereads_before,
            "the re-read must be the watermark's own (key equality held)"
        );

        // Trusted arm: same stale row, recorded far clear of the racy
        // window — the memo SERVES it, so the arm above was decided by the
        // watermark, not by paranoia.
        let mut cache = DomainCache::new();
        cache.root(&root).expect("calibrate + baseline");
        let far_future = (mtime.0 + 1_000_000, mtime.1);
        implant(&mut cache, &root, "x.md", stale, Some(far_future));
        let served = cache.root(&root).expect("observe");
        assert_ne!(served, disk, "the trusted row must serve the memo digest");
        let mut oracle = DomainCache::new();
        oracle.root(&root).expect("observe");
        let expected = {
            // Fold the oracle's leaves with x.md's digest swapped for the
            // stale one — the root the memo-served pass must answer.
            let mut leaves = oracle.leaf_digests();
            leaves.insert(PathBuf::from("x.md"), stale);
            let refs: Vec<(&[u8], [u8; 32])> = leaves
                .iter()
                .map(|(rel, d)| (super::hash_name(rel), *d))
                .collect();
            super::served_root(
                &refs,
                super::domain::Domain::load(&root)
                    .expect("domain")
                    .version(),
            )
        };
        assert_eq!(served, expected);
    }

    /// A spoiled record (`seen: None`) never trusts, whatever its key — the
    /// deliberate-spoil half of §6.2 row 1 (the overlay's posture, and every
    /// suspect/fenced read's).
    #[test]
    fn a_spoiled_record_is_re_read_despite_a_matching_key() {
        const OLD: &[u8] = b"stale bytes\n";
        const NEW: &[u8] = b"fresh bytes\n";
        let (_tmp, root) = workspace(&[("x.md", NEW)]);
        let mut cache = DomainCache::new();
        cache.root(&root).expect("baseline");
        implant(&mut cache, &root, "x.md", model::leaf_digest(OLD), None);
        let served = cache.root(&root).expect("observe");
        let (_, disk) = super::domain_snapshot(&root).expect("snapshot");
        assert_eq!(served, disk, "a spoiled record must fail toward reading");
    }

    /// merkle-spec §6.7, the named document: a record stands only for the
    /// same file on a record clear of its racy window, or for absence on
    /// both sides.
    #[test]
    fn a_member_record_stands_only_for_the_trusted_same_file() {
        const BYTES: &[u8] = b"# X\n";
        let (_tmp, root) = workspace(&[("x.md", BYTES)]);
        let mut cache = DomainCache::new();
        cache.root(&root).expect("calibrate + baseline");
        let x = Path::new("x.md");
        let on_disk = StatKey::of_path(&root.0.join(x))
            .expect("stat")
            .expect("present");
        let (_, _, _, mtime, _) = on_disk.raw_parts();
        let digest = model::leaf_digest(BYTES);

        implant(&mut cache, &root, "x.md", digest, Some(mtime));
        assert!(
            !cache.records_member(x, Some(&on_disk)),
            "a record inside its racy window stood"
        );
        implant(&mut cache, &root, "x.md", digest, None);
        assert!(
            !cache.records_member(x, Some(&on_disk)),
            "a spoiled record stood"
        );
        implant(
            &mut cache,
            &root,
            "x.md",
            digest,
            Some((mtime.0 + 1_000_000, mtime.1)),
        );
        assert!(
            cache.records_member(x, Some(&on_disk)),
            "a trusted record of the same file did not stand"
        );

        std::fs::write(root.0.join(x), b"# X, rewritten\n").expect("rewrite");
        let moved = StatKey::of_path(&root.0.join(x))
            .expect("stat")
            .expect("present");
        assert!(
            !cache.records_member(x, Some(&moved)),
            "the record stood for another file"
        );
        assert!(
            !cache.records_member(x, None),
            "the record stood for a file that is gone"
        );

        let none = Path::new("none.md");
        assert!(cache.records_member(none, None), "absent on both sides");
        assert!(
            !cache.records_member(none, Some(&on_disk)),
            "a file the memo does not record stood"
        );
    }

    /// Gate 2 (card stable-read-protocol): fixture-induced event loss lands
    /// in the LOUD untrusted state, visibly — and a completed observation
    /// re-baselines past it, while a virgin cache and an unabsorbed loss
    /// both report untrusted.
    #[test]
    fn event_loss_lands_in_the_loud_untrusted_state() {
        let (_tmp, root) = workspace(&[("a.md", b"# A\n")]);
        let mut cache = DomainCache::new();
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "a virgin cache vouches for nothing"
        );

        cache.root(&root).expect("baseline");
        assert_eq!(cache.guard_currency(), stable::GuardCurrency::Trusted);

        // The fixture-induced loss: the watcher's handle reports overflow.
        cache.feed_gen().note_loss("fixture-induced overflow");
        let stable::GuardCurrency::Untrusted { reason } = cache.guard_currency() else {
            panic!("event loss must drop guard currency, visibly");
        };
        assert!(
            reason.contains("event loss"),
            "the untrusted state names its cause: {reason}"
        );

        // A completed full observation absorbs the loss (the pass IS the
        // rescan ladder's full-sweep floor).
        cache.root(&root).expect("re-baseline");
        assert_eq!(cache.guard_currency(), stable::GuardCurrency::Trusted);
    }

    /// Unknown capability: a workspace whose `.meridian/` cannot be probed
    /// serves — correctly — but trusts NO stat identity (every pass re-reads
    /// every member) and reports untrusted for the whole workspace open.
    #[cfg(unix)]
    #[test]
    fn an_unprobeable_backend_is_loud_and_never_trusts() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, root) = workspace(&[("a.md", b"# A\n"), ("b.md", b"# B\n")]);
        // An unwritable pre-existing .meridian: the probe cannot create its
        // file, so calibration is Unavailable for this workspace open.
        let meridian = root.0.join(".meridian");
        std::fs::create_dir(&meridian).expect("mkdir");
        std::fs::set_permissions(&meridian, std::fs::Permissions::from_mode(0o555)).expect("chmod");

        let mut cache = DomainCache::new();
        let r1 = cache.root(&root).expect("serving continues");
        let reads_cold = cache.leaves_read();
        assert!(
            matches!(
                cache.calibration(),
                Some(stable::Calibration::Unavailable { .. })
            ),
            "the probe failure is recorded, not guessed around"
        );
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "unknown capability is untrusted for the whole open"
        );

        // Never silent trust: a quiet pass re-reads every member.
        let r2 = cache.root(&root).expect("quiet pass");
        assert_eq!(r1, r2);
        assert_eq!(
            cache.leaves_read(),
            reads_cold * 2,
            "an uncalibrated backend trusts no stat identity"
        );

        // Restore write access so the tempdir can clean up.
        std::fs::set_permissions(&meridian, std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
    }

    /// Codex F8 fixture: inject an all-equal stamp ladder. Calibration is
    /// `Unavailable` (not `Measured`), `guard_currency` is `Untrusted`, and
    /// the next observe re-reads every member.
    #[test]
    fn an_all_equal_calibration_ladder_is_unavailable_and_never_trusts() {
        let (_tmp, root) = workspace(&[("a.md", b"# A\n"), ("b.md", b"# B\n")]);
        let _guard = stable::inject_stamp_ladder(vec![(10, 0); 24]);
        let mut cache = DomainCache::new();
        let r1 = cache.root(&root).expect("serving continues");
        assert!(
            matches!(
                cache.calibration(),
                Some(stable::Calibration::Unavailable { .. })
            ),
            "no-tick must be Unavailable, not Measured: {:?}",
            cache.calibration()
        );
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "no-tick capability is untrusted for the whole open"
        );
        let reads_cold = cache.leaves_read();
        let r2 = cache.root(&root).expect("quiet pass");
        assert_eq!(r1, r2);
        assert_eq!(
            cache.leaves_read(),
            reads_cold * 2,
            "an uncalibrated backend trusts no stat identity"
        );
    }

    /// Codex F7 fixture: list `notes/x.md`, swap `notes` for an out-of-tree
    /// symlink, observe. The open walk is directory-fd `openat` per
    /// component (`O_NOFOLLOW` on every step, `O_DIRECTORY` on
    /// intermediates) — not `openat2`/`RESOLVE_NO_SYMLINKS`. Outside bytes
    /// must not enter the fold: the observe refuses, or it re-walks and
    /// drops the member.
    #[cfg(unix)]
    #[test]
    fn intermediate_symlink_swap_does_not_fold_outside_bytes() {
        let outside = tempfile::tempdir().expect("outside");
        let outside_bytes: &[u8] = b"# OUTSIDE\n";
        std::fs::write(outside.path().join("x.md"), outside_bytes).expect("outside bytes");

        let (_tmp, root) = workspace(&[("notes/x.md", b"# INSIDE\n")]);
        let mut cache = DomainCache::new();
        cache.root(&root).expect("baseline");

        // Pin the parent listing against the post-swap root identity so the
        // next walk still descends into `notes` as a directory — the
        // walk-then-swap hole. `notes/` itself is left unpinned: `scan_dir`
        // re-enumerates through the symlink and lists `x.md`.
        let root_entries = cache
            .dirs
            .get(Path::new(""))
            .expect("root listing")
            .entries
            .clone();
        let notes = root.0.join("notes");
        std::fs::remove_dir_all(&notes).expect("remove notes");
        std::os::unix::fs::symlink(outside.path(), &notes).expect("symlink notes");
        let root_key = StatKey::of_path(&root.0)
            .expect("stat")
            .expect("root present");
        let far = {
            let (_, _, _, mtime, _) = root_key.raw_parts();
            Some((mtime.0 + 1_000_000, mtime.1))
        };
        cache.dirs.insert(
            PathBuf::new(),
            super::DirSeen {
                key: root_key,
                seen: far,
                entries: root_entries,
            },
        );

        let outside_digest = model::leaf_digest(outside_bytes);
        if cache.root(&root).is_ok() {
            assert_ne!(
                cache.leaf_digests().get(Path::new("notes/x.md")).copied(),
                Some(outside_digest),
                "outside bytes must not enter the fold"
            );
        }
    }

    /// The law's other half: a symlink in the ROOT's own prefix is followed,
    /// because the root is the anchor, not a member — the macOS `/var` →
    /// `/private/var` `$TMPDIR` shape, which refused every fixture on a mac
    /// before 2026-08-22. The member below it still reads `O_NOFOLLOW`.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_follows_a_symlink_in_the_roots_own_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let notes = tmp.path().join("notes");
        std::fs::create_dir(&notes).expect("mkdir");
        std::fs::write(notes.join("x.md"), b"# INSIDE\n").expect("inside");

        let anchor = tempfile::tempdir().expect("anchor");
        let via_link = anchor.path().join("link-to-root");
        std::os::unix::fs::symlink(tmp.path(), &via_link).expect("root-prefix symlink");
        let mut f = super::open_nofollow(&via_link, Path::new("notes/x.md"))
            .expect("a symlink in the root's own prefix is the anchor, never a refusal");
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut bytes).expect("read");
        assert_eq!(bytes, b"# INSIDE\n");

        // Same anchored root, a link BELOW it: still refused.
        std::os::unix::fs::symlink(notes.join("x.md"), notes.join("link.md")).expect("member link");
        let err = super::open_nofollow(&via_link, Path::new("notes/link.md"))
            .expect_err("a member symlink under a prefix-linked root still refuses");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    /// The directory-fd `openat` walk named above: an intermediate symlink
    /// STRICTLY BELOW the root is `ELOOP`/`ENOTDIR`, a real nested file still
    /// opens, a basename symlink still refuses, an absolute member path is
    /// refused as input.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_directory_fd_openat_refuses_intermediate_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("x.md"), b"# OUTSIDE\n").expect("outside");
        let notes = tmp.path().join("notes");
        std::fs::create_dir(&notes).expect("mkdir");
        let nested = notes.join("x.md");
        std::fs::write(&nested, b"# INSIDE\n").expect("inside");
        super::open_nofollow(tmp.path(), Path::new("notes/x.md")).expect("real nested file opens");

        std::fs::remove_dir_all(&notes).expect("remove notes");
        std::os::unix::fs::symlink(outside.path(), &notes).expect("symlink");
        let err = super::open_nofollow(tmp.path(), Path::new("notes/x.md"))
            .expect_err("intermediate symlink must refuse");
        // Linux: O_DIRECTORY|O_NOFOLLOW on a symlink is ENOTDIR (the
        // symlink inode is not a directory). Darwin: ELOOP. Either is a
        // refusal — the walk did not follow.
        let errno = err.raw_os_error();
        assert!(
            errno == Some(libc::ELOOP) || errno == Some(libc::ENOTDIR),
            "directory-fd openat walk refuses a symlink component (ELOOP or ENOTDIR): {err}"
        );

        std::fs::write(tmp.path().join("real.md"), b"ok\n").expect("real");
        std::os::unix::fs::symlink(tmp.path().join("real.md"), tmp.path().join("link.md"))
            .expect("basename symlink");
        let err = super::open_nofollow(tmp.path(), Path::new("link.md"))
            .expect_err("basename symlink must refuse");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        super::open_nofollow(tmp.path(), Path::new("real.md")).expect("real file still opens");

        let err = super::open_nofollow(tmp.path(), &tmp.path().join("real.md"))
            .expect_err("an absolute member path is not a path under the root");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// The dir-listing memo rides the same trust close: a listing recorded
    /// inside its racy window re-enumerates despite an unmoved directory
    /// key, so a same-quantum entry change can never hide behind the
    /// listing memo (the "bytes outside the fold" hazard).
    #[test]
    fn a_racy_dir_listing_is_re_enumerated() {
        let (_tmp, root) = workspace(&[("notes/a.md", b"# A\n")]);
        let mut cache = DomainCache::new();
        cache.root(&root).expect("baseline");
        let listings_warm = cache.listings();

        // Spoil the notes/ listing record: same key, seen at its own mtime.
        let key = StatKey::of_path(&root.0.join("notes"))
            .expect("stat")
            .expect("present");
        let seen = {
            let (_, _, _, mtime, _) = key.raw_parts();
            Some(mtime)
        };
        let prior = cache
            .dirs
            .get(Path::new("notes"))
            .expect("memoized")
            .clone();
        cache.dirs.insert(
            PathBuf::from("notes"),
            super::DirSeen {
                key,
                seen,
                entries: prior.entries,
            },
        );
        cache.root(&root).expect("observe");
        assert!(
            cache.listings() > listings_warm,
            "a racy listing record must re-enumerate"
        );
    }

    /// Round 5 row 5 (merkle-spec §6.2): `DomainCache::trusts_guarded_read`
    /// refuses raw `StatKey` reuse whenever the pre-hold read is unsettled
    /// (`seen: None`), inside the calibrated racy window, or under
    /// `Calibration::Unavailable`, and trusts it once aged clear of the
    /// calibrated granule.
    #[test]
    fn trusts_guarded_read_enforces_racy_window_and_calibration() {
        let (_tmp, root) = workspace(&[("notes/a.md", b"# A\n")]);
        let abs = root.0.join("notes/a.md");
        let meta = std::fs::symlink_metadata(&abs).expect("stat");
        let key = StatKey::of(&meta);
        let (_, _, _, mtime, ctime) = key.raw_parts();
        let newest_sec = mtime.0.max(ctime.0);

        let mut cache = DomainCache::new();
        cache.calibration = Some(stable::Calibration::Measured {
            granule_ns: 1_000_000_000,
        });

        let racy_read = super::GuardedLeafRead {
            key,
            digest: model::leaf_digest(b"# A\n"),
            seen: Some((newest_sec, mtime.1.max(ctime.1))),
        };
        assert!(
            !cache.trusts_guarded_read(&racy_read, &meta),
            "same-tick guarded read must not be trusted from StatKey alone"
        );

        let unsettled = super::GuardedLeafRead {
            key,
            digest: model::leaf_digest(b"# A\n"),
            seen: None,
        };
        assert!(
            !cache.trusts_guarded_read(&unsettled, &meta),
            "unsettled/spoiled guarded read must not be trusted"
        );

        let aged_read = super::GuardedLeafRead {
            key,
            digest: model::leaf_digest(b"# A\n"),
            seen: Some((newest_sec + 10, 0)),
        };
        assert!(
            cache.trusts_guarded_read(&aged_read, &meta),
            "guarded read aged clear of granule must be trusted when StatKey matches"
        );

        cache.calibration = Some(stable::Calibration::Unavailable {
            reason: "injected unavailable".into(),
        });
        assert!(
            !cache.trusts_guarded_read(&aged_read, &meta),
            "Calibration::Unavailable must never trust StatKey"
        );
    }

    /// PR #620 review P2 (`crates/fs/src/lib.rs`): `trusts_guarded_read` must
    /// stay O(1) with zero I/O or calibration sleep under `Mutex<DomainCache>`.
    /// When `calibration` is `None` (e.g. after `checkpoint::restore`), it must
    /// return `false` without calibrating or touching `.meridian/`.
    #[test]
    fn trusts_guarded_read_with_no_calibration_returns_false_without_io() {
        let (_tmp, root) = workspace(&[("notes/a.md", b"# A\n")]);
        let abs = root.0.join("notes/a.md");
        let meta = std::fs::symlink_metadata(&abs).expect("stat");
        let key = StatKey::of(&meta);
        let (_, _, _, mtime, ctime) = key.raw_parts();
        let newest_sec = mtime.0.max(ctime.0);

        let cache = DomainCache::new();
        assert!(cache.calibration.is_none());
        assert!(!root.0.join(".meridian").exists());

        let aged_read = super::GuardedLeafRead {
            key,
            digest: model::leaf_digest(b"# A\n"),
            seen: Some((newest_sec + 10, 0)),
        };
        assert!(
            !cache.trusts_guarded_read(&aged_read, &meta),
            "uncalibrated cache must not trust StatKey"
        );
        assert!(
            cache.calibration.is_none(),
            "trusts_guarded_read must not calibrate under Mutex<DomainCache>"
        );
        assert!(
            !root.0.join(".meridian").exists(),
            "trusts_guarded_read must not touch .meridian/ under Mutex<DomainCache>"
        );
    }

    /// Ruling C1, Unit 4: `file_scope_token` computes a file-scope token
    /// directly from the record and domain config on disk, byte-identical to
    /// `DomainCache::scope_token`, while returning `Ok(None)` for folder, root,
    /// kind-conflict, symlink, and non-normalized scopes.
    #[test]
    fn file_scope_token_matches_scope_token_and_declines_folders_and_root() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n\nbody\n"),
            ("sub/b.md", b"# B\n\nnested\n"),
            ("empty.md", b""),
            ("raw.md", b"\xff\xfe non-utf8 leaf\n"),
            ("dir.md/inner.md", b"# Inner\n"),
            ("notes.txt", b"not markdown\n"),
            (".hidden.md", b"# Hidden\n"),
            ("ignored/skip.md", b"# Skip\n"),
            (
                "meridian/domain.md",
                b"---\nversion: 2\nignore:\n  - \"ignored/**\"\n---\n",
            ),
        ]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.0.join("a.md"), root.0.join("link.md"))
                .expect("leaf symlink");
            std::os::unix::fs::symlink(root.0.join("sub"), root.0.join("linkdir"))
                .expect("dir symlink");
        }

        let mut cache = DomainCache::new();
        cache.root(&root).expect("full tree baseline");

        for rel in [
            "a.md",
            "sub/b.md",
            "empty.md",
            "raw.md",
            "meridian/domain.md",
            "notes.txt",
            ".hidden.md",
            "ignored/skip.md",
            "no/such.md",
        ] {
            let p = Path::new(rel);
            let full = cache.scope_token(p).expect("full tree scope_token");
            let direct = super::file_scope_token(&root, p)
                .expect("file_scope_token ok")
                .expect("eligible file scope");
            assert_eq!(
                direct, full,
                "file_scope_token must be byte-identical to DomainCache::scope_token for {rel}"
            );
        }

        // Folder, root, kind-conflict, non-normalized, escaping, and symlink
        // scopes decline the file-only path (`Ok(None)`) so the whole-tree
        // path handles them.
        for decline in [
            "",
            "sub",
            "dir.md",
            "no/folder",
            "../a.md",
            "/a.md",
            "./a.md",
            "sub//b.md",
            "a.md/",
            "a.md/child.md",
        ] {
            assert_eq!(
                super::file_scope_token(&root, Path::new(decline)).expect("decline ok"),
                None,
                "scope {decline:?} must fall through to whole-tree path"
            );
        }
        #[cfg(unix)]
        for sym in ["link.md", "linkdir/b.md"] {
            assert_eq!(
                super::file_scope_token(&root, Path::new(sym)).expect("symlink decline ok"),
                None,
                "symlink scope {sym:?} must fall through to whole-tree path"
            );
        }

        // Dual domain config ambiguity still refuses identically.
        std::fs::write(root.0.join("mdfs_config.yaml"), "version: 1\n").expect("legacy config");
        assert!(
            super::file_scope_token(&root, Path::new("a.md")).is_err(),
            "dual domain config must refuse"
        );
    }

    /// The listings a sweep commits keep nothing at or under a directory that
    /// was checked beside it: they may name a file that is gone.
    #[test]
    fn a_sweep_keeps_no_listing_of_a_directory_checked_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        for rel in ["d/sub", "da", "e"] {
            std::fs::create_dir_all(root.0.join(rel)).unwrap();
        }
        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
        memo.note_concurrent_prefix(Path::new("d"));
        memo.try_commit_root_sweep(sweep).unwrap();
        for (rel, kept) in [("d", false), ("d/sub", false), ("da", true), ("e", true)] {
            assert_eq!(memo.dirs.get(Path::new(rel)).is_some(), kept, "{rel}");
        }
    }

    /// `note_concurrent_prefix_observed_at` suppresses a prefix only for sweeps
    /// prepared strictly before `observed_at`, across single, overlapping, and
    /// cancelled sweeps, and never livelocks a scope-changing sweep.
    #[test]
    fn concurrent_prefix_orders_overlapping_sweeps_and_scope_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        std::fs::write(root.0.join("a.md"), "# A\n").unwrap();
        std::fs::write(root.0.join("d/x.md"), "# X v1\n").unwrap();

        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();

        // 1. Look stamped BEFORE sweep prepared must not suppress newer writes.
        let before_sweep = crate::ObservationOrder::now();
        std::fs::write(root.0.join("d/x.md"), "# X v2\n").unwrap();
        std::fs::write(root.0.join("d/new.md"), "# New\n").unwrap();
        let sweep = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        memo.note_concurrent_prefix_observed_at(Path::new("d"), before_sweep);
        let committed = memo.try_commit_root_sweep(sweep).unwrap();
        let disk = crate::domain_snapshot(&root).unwrap().1;
        assert!(matches!(committed, crate::SweepCommit::Committed(r) if r == disk));

        // 2. Overlapping sweeps S1 (before look) and S2 (after look): when S2
        // drops while S1 is still active, the look still protects S1 from
        // restoring a file deleted before the look.
        std::fs::write(root.0.join("d/ghost.md"), "# Ghost\n").unwrap();
        let s1 = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        std::fs::remove_file(root.0.join("d/ghost.md")).unwrap();
        let after_delete = crate::ObservationOrder::now();
        let s2 = memo.prepare_root_sweep(&root, scope.clone());
        drop(s2);
        memo.note_concurrent_prefix_observed_at(Path::new("d"), after_delete);
        let committed = memo.try_commit_root_sweep(s1).unwrap();
        let disk = crate::domain_snapshot(&root).unwrap().1;
        assert!(matches!(committed, crate::SweepCommit::Committed(r) if r == disk));

        // 3. Scope-changing sweep that meets any noted prefix commits on
        // attempt 1 without Retry, and marks Untrusted via a loss so one
        // follow-up same-scope sweep settles any file newly admitted under it.
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nignore:\n  - \"tmp/**\"\n---\n",
        )
        .unwrap();
        let new_scope = crate::domain::Scope::load(&root).unwrap();
        let prep = memo.prepare_root_sweep(&root, new_scope);
        let out = prep.run(&root).unwrap();
        memo.note_concurrent_prefix(Path::new("d"));
        let committed = memo.try_commit_root_sweep(out).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(memo.pending_losses(), 1);

        // 4. Scope-changing sweep whose diff touches a leaf under a noted
        // prefix commits whole (no Retry) and marks Untrusted via a loss.
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();
        let drop_d_scope = crate::domain::Scope::load(&root).unwrap();
        let prep = memo.prepare_root_sweep(&root, drop_d_scope);
        let out = prep.run(&root).unwrap();
        memo.note_concurrent_prefix(Path::new("d"));
        let committed = memo.try_commit_root_sweep(out).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(memo.pending_losses(), 1);

        // 5. Overlapping prefix window `[started_at, finished_at]` around a
        // same-scope sweep keeps the sweep's newer reads and marks Untrusted.
        std::fs::write(root.0.join("meridian/domain.md"), "---\nignore: []\n---\n").unwrap();
        memo.root(&root).unwrap();
        let look_started = crate::ObservationOrder::now();
        std::fs::write(root.0.join("d/overlap.md"), "# Overlap\n").unwrap();
        let s_overlap = memo
            .prepare_root_sweep(&root, crate::domain::Scope::load(&root).unwrap())
            .run(&root)
            .unwrap();
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_overlap).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(memo.pending_losses(), 1);
        assert!(memo.fold_at(Path::new("d/overlap.md")).is_ok());

        // 6. Repeating an identical window on an already-present prefix at
        // `RECENT_OVERLAY_CAP` is elided without clearing the map or bumping
        // `evicted_prefix_seq`.
        memo.root(&root).unwrap();
        let hold = memo.prepare_root_sweep(&root, crate::domain::Scope::load(&root).unwrap());
        let evicted_before = memo.evicted_prefix_seq;
        let t_p0 = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("p0"), t_p0, t_p0);
        for i in 1..crate::RECENT_OVERLAY_CAP {
            memo.note_concurrent_prefix(Path::new(&format!("p{i}")));
        }
        assert_eq!(memo.evicted_prefix_seq, evicted_before);
        memo.note_concurrent_prefix_window(Path::new("p0"), t_p0, t_p0);
        assert_eq!(
            memo.evicted_prefix_seq, evicted_before,
            "duplicate prefix window at cap must not clear the map"
        );
        drop(hold);
    }

    /// Evicting the prefix map at `RECENT_OVERLAY_CAP` must record the prior
    /// `prefix_seq` (the highest evicted entry) in `evicted_prefix_seq`, not
    /// the newly inserted entry's incremented `prefix_seq`. Otherwise a sweep
    /// prepared right before the overflow entry (`since_prefix == cap`) suffers
    /// a spurious eviction (`None`).
    #[test]
    fn prefix_cap_eviction_does_not_evict_newly_inserted_prefix_seq() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A\n").unwrap();

        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();
        let hold = memo.prepare_root_sweep(&root, crate::domain::Scope::load(&root).unwrap());
        for i in 0..crate::RECENT_OVERLAY_CAP {
            memo.note_concurrent_prefix(Path::new(&format!("p{i}")));
        }
        let seq_at_cap = memo.prefix_seq;
        let sweep_at_cap_order = crate::ObservationOrder::now();

        memo.note_concurrent_prefix(Path::new("p_overflow"));

        assert_eq!(
            memo.evicted_prefix_seq, seq_at_cap,
            "evicted_prefix_seq must record the last evicted seq, not the newly inserted seq"
        );
        assert_eq!(memo.prefix_seq, seq_at_cap + 1);
        let recent = memo.recent_prefixes_since(seq_at_cap, sweep_at_cap_order, sweep_at_cap_order);
        assert!(
            recent.is_some(),
            "a sweep prepared at seq_at_cap must see p_overflow without spurious eviction"
        );
        assert!(
            recent.unwrap().suppress.contains(Path::new("p_overflow")),
            "p_overflow must still be suppressed for the sweep prepared right before it"
        );
        assert!(
            memo.recent_prefixes_since(seq_at_cap - 1, sweep_at_cap_order, sweep_at_cap_order)
                .is_none(),
            "a sweep prepared before the evicted entries must still see eviction"
        );
        drop(hold);
    }

    /// A scope-widening floor sweep that walked an empty newly-admitted
    /// directory before a file arrived there and a concurrent prefix note ran
    /// (without bumping `mut_seq` because `old_scope` filtered the file out)
    /// must still commit `new_scope` on attempt 1 (no livelock) AND mark
    /// `Untrusted` via a loss so one same-scope warm sweep absorbs the new file.
    #[test]
    fn scope_widening_sweep_with_concurrent_prefix_note_stays_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(root.0.join("a.md"), "# A\n").unwrap();
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();

        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();

        // Widen scope to admit `d/**` while `d/` is still empty.
        std::fs::write(root.0.join("meridian/domain.md"), "---\nignore: []\n---\n").unwrap();
        memo.feed_gen().note_loss("domain_config");
        let new_scope = crate::domain::Scope::load(&root).unwrap();
        let out = memo
            .prepare_root_sweep(&root, new_scope)
            .run(&root)
            .unwrap();

        // `d/new.md` arrives after the sweep walked empty `d/`; under old_scope
        // `set_overlay_leaf` / `enter_unlisted` filters it out (`mut_seq`
        // unchanged), leaving only the concurrent prefix note on `d`.
        std::fs::write(root.0.join("d/new.md"), "# New\n").unwrap();
        memo.note_concurrent_prefix(Path::new("d"));

        let committed = memo.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(committed, crate::SweepCommit::Committed(_)),
            "scope-widening sweep must still commit whole on attempt 1 without Retry"
        );
        assert!(
            memo.pending_losses() > 0,
            "scope-widening sweep that met a noted prefix must stay Untrusted so a same-scope warm sweep absorbs d/new.md"
        );
    }

    /// An overlapping prefix window `[started_at, finished_at)` around a
    /// same-scope floor sweep must commit `Trusted` (zero
    /// `unwatched-look-overlapped-sweep` loss) when the sweep and the memo
    /// after the look agree on every leaf under the prefix (quiet overlap or
    /// identical update), while still noting `unwatched-look-overlapped-sweep`
    /// whenever the sweep and look disagree (phantom file, stale digest,
    /// overlay missed by the sweep, or deletion missed by the look).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn overlapping_prefix_window_without_disagreement_commits_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        std::fs::write(root.0.join("a.md"), "# A\n").unwrap();
        std::fs::write(root.0.join("d/keep.md"), "# Keep\n").unwrap();

        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();

        // A. Quiet overlap: neither the sweep nor the memo changed under `d`.
        let look_started = crate::ObservationOrder::now();
        let s_quiet = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_quiet).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            0,
            "quiet overlapping look under `d` must not note unwatched-look-overlapped-sweep"
        );

        // B. Identical update: both the look and the sweep observed `d/new.md`
        // with the exact same digest.
        let new_bytes = b"# New\n";
        std::fs::write(root.0.join("d/new.md"), new_bytes).unwrap();
        let look_started = crate::ObservationOrder::now();
        let s_agree = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        let _ = memo.absorb_leaf_at(
            Path::new("d/new.md"),
            model::leaf_digest(new_bytes),
            look_started,
        );
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_agree).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            0,
            "overlapping look and sweep agreeing on d/new.md must commit Trusted"
        );

        // C. Genuine disagreement (PR #647 Row 3): sweep saw transient
        // `d/phantom.md` that the look observed absent.
        let look_started = crate::ObservationOrder::now();
        std::fs::write(root.0.join("d/phantom.md"), "# Phantom\n").unwrap();
        let s_phantom = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        std::fs::remove_file(root.0.join("d/phantom.md")).unwrap();
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_phantom).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            1,
            "sweep reading transient d/phantom.md absent from memo must stay Untrusted"
        );

        // D1. Genuine disagreement (FeedAbsorb): overlapping look absorbed
        // `d/from_look.md` that the sweep did not see -> PR #711 requires Retry.
        memo.root(&root).unwrap();
        assert_eq!(memo.pending_losses(), 0);
        let look_started = crate::ObservationOrder::now();
        let s_missed = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        let look_bytes = b"# From Look\n";
        std::fs::write(root.0.join("d/from_look.md"), look_bytes).unwrap();
        let _ = memo.absorb_leaf_at(
            Path::new("d/from_look.md"),
            model::leaf_digest(look_bytes),
            look_started,
        );
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_missed).unwrap();
        assert!(
            matches!(committed, crate::SweepCommit::Retry),
            "unseen FeedAbsorb under overlapping look must Retry: got {committed:?}"
        );

        // D2. Genuine disagreement (WriteDoor overlay under overlapped prefix):
        // write-door overlay `d/from_door.md` absent from overlapping sweep
        // must stay Untrusted via overlapped_prefixes_agree.
        memo.root(&root).unwrap();
        assert_eq!(memo.pending_losses(), 0);
        let look_started = crate::ObservationOrder::now();
        let s_missed_door = memo
            .prepare_root_sweep(&root, scope.clone())
            .run(&root)
            .unwrap();
        let door_bytes = b"# From Door\n";
        std::fs::write(root.0.join("d/from_door.md"), door_bytes).unwrap();
        let _ = memo.overlay_leaf(Path::new("d/from_door.md"), model::leaf_digest(door_bytes));
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_missed_door).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            1,
            "write-door overlay absent from overlapping sweep must stay Untrusted"
        );

        // E. Genuine disagreement: sweep observed `d/new.md` vanished while
        // the memo (and look) still hold it.
        memo.root(&root).unwrap();
        assert_eq!(memo.pending_losses(), 0);
        let look_started = crate::ObservationOrder::now();
        std::fs::remove_file(root.0.join("d/new.md")).unwrap();
        let s_del = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
        std::fs::write(root.0.join("d/new.md"), new_bytes).unwrap();
        let look_finished = crate::ObservationOrder::now();
        memo.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);
        let committed = memo.try_commit_root_sweep(s_del).unwrap();
        assert!(matches!(committed, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            1,
            "sweep observing vanished d/new.md still present in memo must stay Untrusted"
        );
    }

    /// A scope-widening floor sweep that meets a concurrent out-of-scope leaf
    /// write (`absorb_leaf`) or removal (`absorb_remove`) under `old_scope`
    /// must still commit `new_scope` on attempt 1 (no livelock) AND leave guard
    /// currency `Untrusted` (`pending_losses() > 0`), while a same-scope sweep
    /// ignores out-of-scope leaf calls completely (`Trusted`, zero overlay churn).
    #[test]
    fn scope_widening_sweep_stays_untrusted_on_out_of_scope_overlay_and_same_scope_ignores_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(root.0.join("a.md"), "# A\n").unwrap();
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();

        let mut memo = DomainCache::default();
        memo.root(&root).unwrap();

        // 1. Same-scope sweep ignores out-of-scope absorb_leaf / absorb_remove.
        let same_scope = crate::domain::Scope::load(&root).unwrap();
        let out_same = memo
            .prepare_root_sweep(&root, same_scope)
            .run(&root)
            .unwrap();
        assert!(
            !memo
                .absorb_leaf(Path::new("d/ignored.md"), model::leaf_digest(b"# I\n"))
                .unwrap()
        );
        assert!(!memo.absorb_remove(Path::new("d/ignored.md")).unwrap());
        let committed_same = memo.try_commit_root_sweep(out_same).unwrap();
        assert!(matches!(committed_same, crate::SweepCommit::Committed(_)));
        assert_eq!(
            memo.pending_losses(),
            0,
            "same-scope sweep must stay Trusted on out-of-scope leaf calls"
        );

        // 2. Scope-widening sweep + out-of-scope absorb_leaf (new file).
        std::fs::write(root.0.join("meridian/domain.md"), "---\nignore: []\n---\n").unwrap();
        memo.feed_gen().note_loss("domain_config");
        let wide_scope = crate::domain::Scope::load(&root).unwrap();
        let out_create = memo
            .prepare_root_sweep(&root, wide_scope)
            .run(&root)
            .unwrap();
        std::fs::write(root.0.join("d/new.md"), "# New\n").unwrap();
        assert!(
            !memo
                .absorb_leaf(Path::new("d/new.md"), model::leaf_digest(b"# New\n"))
                .unwrap()
        );
        let committed_create = memo.try_commit_root_sweep(out_create).unwrap();
        assert!(
            matches!(committed_create, crate::SweepCommit::Committed(_)),
            "scope-widening sweep must commit new_scope on attempt 1 without Retry"
        );
        assert!(
            memo.pending_losses() > 0,
            "scope-widening sweep meeting out-of-scope absorb_leaf must stay Untrusted"
        );

        // 3. Scope-widening sweep + out-of-scope absorb_remove (deleted file).
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();
        std::fs::write(root.0.join("d/gone.md"), "# Gone\n").unwrap();
        memo.root(&root).unwrap();

        std::fs::write(root.0.join("meridian/domain.md"), "---\nignore: []\n---\n").unwrap();
        memo.feed_gen().note_loss("domain_config");
        let wide_scope2 = crate::domain::Scope::load(&root).unwrap();
        let out_remove = memo
            .prepare_root_sweep(&root, wide_scope2)
            .run(&root)
            .unwrap();
        std::fs::remove_file(root.0.join("d/gone.md")).unwrap();
        assert!(!memo.absorb_remove(Path::new("d/gone.md")).unwrap());
        let committed_remove = memo.try_commit_root_sweep(out_remove).unwrap();
        assert!(
            matches!(committed_remove, crate::SweepCommit::Committed(_)),
            "scope-widening sweep must commit new_scope on attempt 1 without Retry"
        );
        assert!(
            memo.pending_losses() > 0,
            "scope-widening sweep meeting out-of-scope absorb_remove must stay Untrusted"
        );
    }

    #[test]
    fn unlocked_root_sweep_preserves_concurrent_overlay_and_newer_observation() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A v1\n").unwrap();
        std::fs::write(root.0.join("b.md"), "# B v1\n").unwrap();

        let mut cache = DomainCache::new();
        let r1 = cache.root(&root).unwrap();

        // External write to a.md before the unlocked sweep starts.
        std::fs::write(root.0.join("a.md"), "# A v2\n").unwrap();
        let domain = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, domain);
        let output = prep.run(&root).unwrap();

        // Simulate a concurrent write door overlaying b.md while the sweep was
        // unlocked. Committing the sweep must absorb a.md=v2 WITHOUT regressing
        // b.md back to v1.
        let b_overlay = model::leaf_digest(b"# B overlay\n");
        assert!(cache.overlay_leaf(Path::new("b.md"), b_overlay).unwrap());

        let committed = cache.commit_root_sweep(&root, output).unwrap();
        assert_ne!(committed, r1);
        let leaves = cache.leaf_digests();
        assert_eq!(
            leaves.get(Path::new("a.md")),
            Some(&model::leaf_digest(b"# A v2\n")),
            "unlocked sweep must absorb external edits"
        );
        assert_eq!(
            leaves.get(Path::new("b.md")),
            Some(&b_overlay),
            "unlocked sweep commit must not regress concurrent own-write overlay"
        );

        // An older unlocked sweep finishing AFTER a newer full observation must
        // yield to the newer observation instead of regressing the memo.
        let domain2 = crate::domain::Scope::load(&root).unwrap();
        let stale_prep = cache.prepare_root_sweep(&root, domain2);
        let stale_out = stale_prep.run(&root).unwrap();

        std::fs::write(root.0.join("a.md"), "# A v3\n").unwrap();
        std::fs::write(root.0.join("b.md"), "# B overlay\n").unwrap();
        let fresher = cache.root(&root).unwrap();
        let after_stale = cache.commit_root_sweep(&root, stale_out).unwrap();
        assert_eq!(
            after_stale, fresher,
            "older unlocked sweep must yield to a newer completed observation"
        );
        assert_eq!(
            cache.leaf_digests().get(Path::new("a.md")),
            Some(&model::leaf_digest(b"# A v3\n")),
        );
    }

    /// A config edited while a sweep is out: the sweep walked under the old
    /// rules and may have read the new config as a member. No root folds that
    /// mix, and the memo is not trusted on it (merkle-spec §6.7).
    #[test]
    fn a_sweep_whose_config_moved_under_it_does_not_commit() {
        let ignores_drafts = "---\nignore:\n  - \"drafts/**\"\n---\n";
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
            ("meridian/domain.md", ignores_drafts.as_bytes()),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        std::fs::write(root.0.join("meridian/domain.md"), "# No rules\n").unwrap();
        let output = prep.run(&root).unwrap();
        let committed = cache.try_commit_root_sweep(output).unwrap();
        assert!(
            matches!(committed, super::SweepCommit::Retry),
            "{committed:?}"
        );
    }

    /// A sweep does not yield to a newer observation when a commit's config
    /// widened the domain after it: the memo lacks the files the rules admit.
    #[test]
    fn a_sweep_does_not_yield_to_a_memo_a_commit_widened() {
        use std::path::Path;
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
            (
                "meridian/domain.md",
                b"---\nignore:\n  - \"drafts/**\"\n---\n".as_slice(),
            ),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let output = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        cache.root(&root).unwrap();
        let widened = "# No rules\n";
        std::fs::write(root.0.join("meridian/domain.md"), widened).unwrap();
        cache
            .overlay_config(
                Path::new("meridian/domain.md"),
                Some(model::leaf_digest(widened.as_bytes())),
                crate::domain::Scope::markdown(widened),
            )
            .unwrap();
        let committed = cache.try_commit_root_sweep(output).unwrap();
        assert!(
            matches!(committed, super::SweepCommit::Retry),
            "{committed:?}"
        );
        assert_eq!(
            cache.root(&root).unwrap(),
            super::domain_snapshot(&root).unwrap().1
        );
    }

    /// The same with the memo replaced while the sweep was out: the new
    /// instance observed the disk, then a commit's config widened its domain.
    #[test]
    fn a_sweep_does_not_yield_to_a_replacing_memo_a_commit_widened() {
        use std::path::Path;
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("drafts/x.md", b"# X\n".as_slice()),
            (
                "meridian/domain.md",
                b"---\nignore:\n  - \"drafts/**\"\n---\n".as_slice(),
            ),
        ]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let output = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        cache = DomainCache::new();
        cache.root(&root).unwrap();
        let widened = "# No rules\n";
        std::fs::write(root.0.join("meridian/domain.md"), widened).unwrap();
        cache
            .overlay_config(
                Path::new("meridian/domain.md"),
                Some(model::leaf_digest(widened.as_bytes())),
                crate::domain::Scope::markdown(widened),
            )
            .unwrap();
        let committed = cache.try_commit_root_sweep(output).unwrap();
        assert!(
            matches!(committed, super::SweepCommit::Retry),
            "{committed:?}"
        );
        assert_eq!(
            cache.root(&root).unwrap(),
            super::domain_snapshot(&root).unwrap().1
        );
    }

    /// The locked observation under a scope the disk has left refuses, and the
    /// memo keeps the state it held.
    #[test]
    fn an_observation_under_a_superseded_scope_leaves_the_memo_as_it_was() {
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A\n".as_slice()),
            ("meridian/domain.md", b"# No rules\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        let held = cache.root(&root).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let ignores_a = "---\nignore:\n  - \"a.md\"\n---\n";
        std::fs::write(root.0.join("meridian/domain.md"), ignores_a).unwrap();
        let refused = cache.observe(&root, &scope, super::ObserveLaw::Plain);
        assert!(matches!(refused, Err(super::ObserveRefusal::ScopeMoved)));
        assert_eq!(cache.overlay_root().unwrap(), held);
        assert_eq!(
            cache.root(&root).unwrap(),
            super::domain_snapshot(&root).unwrap().1
        );
    }

    /// A config can move the domain version and no leaf: no root under the old
    /// version stays cached.
    #[test]
    fn a_version_that_moved_alone_leaves_no_cached_root() {
        let (_tmp, root) = workspace(&[("a.md", b"# A\n".as_slice())]);
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        std::fs::write(root.0.join("mdfs_config.yaml"), "version: 1\n").unwrap();
        let leaves = cache.domain_leaves(&root).unwrap();
        assert_eq!(cache.served_cached(), None);
        assert_eq!(cache.overlay_root().unwrap(), leaves.root());
    }

    #[test]
    fn overlapping_unlocked_sweeps_never_yield_to_older_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A v1\n").unwrap();

        let feed = stable::FeedGen::default();
        let mut cache = DomainCache::with_feed(feed.clone());
        let r1 = cache.root(&root).unwrap();

        // Sweep A starts at v1 before the foreign write and feed loss.
        let domain = crate::domain::Scope::load(&root).unwrap();
        let prep_a = cache.prepare_root_sweep(&root, domain.clone());
        let out_a = prep_a.run(&root).unwrap();

        // Foreign write + event loss land between Sweep A's start and Sweep B's start.
        std::fs::write(root.0.join("a.md"), "# A v2\n").unwrap();
        feed.note_loss("test-loss");
        assert!(matches!(
            cache.guard_currency(),
            stable::GuardCurrency::Untrusted { .. }
        ));

        // Sweep B starts strictly AFTER Sweep A and observes v2 + post-loss.
        let prep_b = cache.prepare_root_sweep(&root, domain);
        let out_b = prep_b.run(&root).unwrap();

        // Older Sweep A commits FIRST; Sweep B commits SECOND and MUST NOT
        // yield to Sweep A's stale v1 or pre-loss `acked_losses`.
        let committed_a = cache.commit_root_sweep(&root, out_a).unwrap();
        assert_eq!(committed_a, r1);
        let committed_b = cache.commit_root_sweep(&root, out_b).unwrap();
        let expected_v2 = super::domain_snapshot(&root).unwrap().1;
        assert_eq!(
            committed_b, expected_v2,
            "newer sweep must never yield to an older overlapping sweep"
        );
        assert!(
            matches!(cache.guard_currency(), stable::GuardCurrency::Trusted),
            "post-loss newer sweep must absorb the loss and restore Trusted"
        );
    }

    #[test]
    fn deduplicated_overlay_tracking_commits_without_overflow_on_hot_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A v1\n").unwrap();
        std::fs::write(root.0.join("hot.md"), "# Hot v0\n").unwrap();

        let mut cache = DomainCache::new();
        let _ = cache.root(&root).unwrap();

        std::fs::write(root.0.join("a.md"), "# A v2\n").unwrap();
        let domain = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, domain);
        let output = prep.run(&root).unwrap();

        // Simulate 5,000 repeated overlays to a hot file while the sweep is in
        // flight: deduplicated path tracking must keep one entry per path and
        // commit cleanly without Retry.
        let mut last_hot = model::leaf_digest(b"# Hot v0\n");
        for i in 1..=5_000usize {
            last_hot = model::leaf_digest(format!("# Hot v{i}\n").as_bytes());
            assert!(cache.overlay_leaf(Path::new("hot.md"), last_hot).unwrap());
        }

        let committed = cache.try_commit_root_sweep(output).unwrap();
        assert!(
            matches!(committed, super::SweepCommit::Committed(_)),
            "deduplicated hot overlays must commit cleanly without Retry: {committed:?}"
        );
        let leaves = cache.leaf_digests();
        assert_eq!(
            leaves.get(Path::new("a.md")),
            Some(&model::leaf_digest(b"# A v2\n"))
        );
        assert_eq!(leaves.get(Path::new("hot.md")), Some(&last_hot));
    }

    #[test]
    fn domain_cache_members_under_isolates_sibling_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("notes/sub")).unwrap();
        std::fs::create_dir_all(root.0.join("notes-2")).unwrap();
        std::fs::write(root.0.join("notes.md"), "# Top\n").unwrap();
        std::fs::write(root.0.join("notes/a.md"), "# A\n").unwrap();
        std::fs::write(root.0.join("notes/sub/b.md"), "# B\n").unwrap();
        std::fs::write(root.0.join("notes-2/c.md"), "# C\n").unwrap();

        let mut cache = DomainCache::new();
        assert_eq!(
            cache.members_under(Path::new("notes")),
            Vec::<PathBuf>::new()
        );

        let _ = cache.root(&root).unwrap();
        assert_eq!(
            cache.members_under(Path::new("notes")),
            vec![PathBuf::from("notes/a.md"), PathBuf::from("notes/sub/b.md")]
        );
        assert_eq!(
            cache.members_under(Path::new("notes/sub")),
            vec![PathBuf::from("notes/sub/b.md")]
        );
        assert_eq!(
            cache.members_under(Path::new("notes-2")),
            vec![PathBuf::from("notes-2/c.md")]
        );
        assert_eq!(
            cache.members_under(Path::new("missing")),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            cache.members_under_capped(Path::new("notes"), 2),
            Some(vec![
                PathBuf::from("notes/a.md"),
                PathBuf::from("notes/sub/b.md")
            ])
        );
        assert_eq!(cache.members_under_capped(Path::new("notes"), 1), None);
    }

    #[cfg(unix)]
    #[test]
    fn read_member_nofollow_rejects_symlinks_and_propagates_dir_err() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        let ext = base.join("ext");
        std::fs::create_dir_all(ws.join("dir_as_md.md")).unwrap();
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ws.join("real.md"), b"# Real\n").unwrap();
        std::fs::write(ext.join("secret.md"), b"# Secret\n").unwrap();
        std::os::unix::fs::symlink(ext.join("secret.md"), ws.join("leaf_link.md")).unwrap();
        std::os::unix::fs::symlink(&ext, ws.join("dir_link")).unwrap();

        assert_eq!(
            super::read_member_nofollow(&ws, Path::new("real.md")).unwrap(),
            Some(b"# Real\n".to_vec())
        );
        assert_eq!(
            super::read_member_nofollow(&ws, Path::new("missing.md")).unwrap(),
            None
        );
        assert_eq!(
            super::read_member_nofollow(&ws, Path::new("leaf_link.md")).unwrap(),
            None
        );
        assert_eq!(
            super::read_member_nofollow(&ws, Path::new("dir_link/secret.md")).unwrap(),
            None
        );
        assert!(super::read_member_nofollow(&ws, Path::new("dir_as_md.md")).is_err());

        // A Unix domain socket is not a member: `open_nofollow` refuses with
        // `ENXIO` and `read_member_nofollow` returns `Ok(None)`.
        let sock_path = ws.join("sock.md");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let err = super::open_nofollow(&ws, Path::new("sock.md"))
            .expect_err("open_nofollow must refuse a Unix domain socket");
        assert_eq!(err.raw_os_error(), Some(libc::ENXIO), "{err}");
        assert_eq!(
            super::read_member_nofollow(&ws, Path::new("sock.md")).unwrap(),
            None
        );
    }

    /// A pipe under a member's name is no member, and nobody waits for its
    /// other end.
    #[cfg(unix)]
    #[test]
    fn a_pipe_under_a_member_name_holds_no_reader() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let pipe = std::ffi::CString::new(ws.join("pipe.md").as_os_str().as_bytes()).unwrap();
        // SAFETY: `pipe` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
        let (done, read) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(super::read_member_nofollow(&ws, Path::new("pipe.md")));
        });
        let read = read
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the pipe holds its reader");
        assert_eq!(read.unwrap(), None);
    }

    /// A pipe under a caller-named path holds no `fs::load` (merkle-spec §6.2),
    /// while a symlink to a regular file still loads and a symlink to a pipe
    /// is refused without waiting.
    #[cfg(unix)]
    #[test]
    fn a_pipe_holds_no_named_load() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let pipe_path = ws.join("pipe.md");
        let pipe = std::ffi::CString::new(pipe_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `pipe` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);

        let ws_direct = ws.clone();
        let (done, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(super::load(&WorkspaceRoot(ws_direct), Path::new("pipe.md")));
        });
        let res = rx.recv_timeout(std::time::Duration::from_secs(3));
        if res.is_err() {
            // Unblock a held blocking open so a red run finishes cleanly.
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe_path);
        }
        let err = res
            .expect("the pipe holds fs::load")
            .expect_err("a pipe must not load as a record");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ENXIO),
            "unexpected error: {err}"
        );

        // Named loads keep following symlinks to regular files.
        std::fs::write(ws.join("target.md"), "# Target\n\nbody\n").unwrap();
        symlink(ws.join("target.md"), ws.join("link.md")).unwrap();
        let doc = super::load(&WorkspaceRoot(ws.clone()), Path::new("link.md"))
            .expect("symlink to regular file still loads");
        assert!(doc.raw.contains("body"));

        // A symlink pointing at a pipe still refuses without waiting.
        symlink(&pipe_path, ws.join("pipe_link.md")).unwrap();
        let ws_link = ws.clone();
        let (done_link, rx_link) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_link.send(super::load(
                &WorkspaceRoot(ws_link),
                Path::new("pipe_link.md"),
            ));
        });
        let link_res = rx_link.recv_timeout(std::time::Duration::from_secs(3));
        if link_res.is_err() {
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe_path);
        }
        let link_err = link_res
            .expect("a symlink to a pipe holds fs::load")
            .expect_err("a symlink to a pipe must not load");
        assert_eq!(
            link_err.raw_os_error(),
            Some(libc::ENXIO),
            "unexpected error: {link_err}"
        );

        // A Unix domain socket is refused with ENXIO without waiting, and
        // `is_non_regular_error` recognizes both ENXIO and BSD/macOS EOPNOTSUPP.
        let sock_path = ws.join("sock.md");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let sock_err = super::read_regular_nonblock(&sock_path)
            .expect_err("a Unix domain socket must not read as a regular file");
        assert_eq!(
            sock_err.raw_os_error(),
            Some(libc::ENXIO),
            "unexpected socket error: {sock_err}"
        );
        assert!(super::is_non_regular_error(&sock_err));
        let eop = std::io::Error::from_raw_os_error(libc::EOPNOTSUPP);
        assert!(super::is_non_regular_error(&eop));
    }

    #[test]
    #[ignore = "325k-entry DomainCache lock-hold measurement harness"]
    #[allow(clippy::print_stderr, clippy::too_many_lines)]
    fn measure_domaincache_lock_holders() {
        use crate::{DirEntryKind, DirSeen, LeafDeltaPlan, RootSweepOutput, SweepCommit};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        const N_LEAVES: usize = 325_609;
        const FILES_PER_DIR: usize = 20;

        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join(".meridian")).unwrap();

        let mut cache = DomainCache::new();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let trust = cache.trust_context(&root);
        let seen_stamp = trust.record_seen();
        let base_key = StatKey {
            dev: 1,
            ino: 1,
            size: 1024,
            mtime: (1_700_000_000, 0),
            ctime: (1_700_000_000, 0),
        };

        let t_setup = Instant::now();
        let mut prior_leaves = model::Leaves::new();
        let mut dir_entries_template = Vec::with_capacity(FILES_PER_DIR);
        for f in 0..FILES_PER_DIR {
            dir_entries_template.push(DirEntryKind {
                name: std::ffi::OsString::from(format!("card-{f:02}.md")),
                is_dir: false,
                is_file: true,
                is_symlink: false,
            });
        }
        let template_arc: Arc<[DirEntryKind]> = dir_entries_template.into();

        let n_dirs = N_LEAVES.div_ceil(FILES_PER_DIR);
        for d in 0..n_dirs {
            let dir_path = PathBuf::from(format!("year=2026/month=12/25-04-sess-{d:05}/tasks"));
            cache.dirs.insert(
                dir_path.clone(),
                DirSeen {
                    key: base_key,
                    seen: seen_stamp,
                    entries: Arc::clone(&template_arc),
                },
            );
            let start = d * FILES_PER_DIR;
            let end = (start + FILES_PER_DIR).min(N_LEAVES);
            for i in start..end {
                let f = i - start;
                let rel = dir_path.join(format!("card-{f:02}.md"));
                let mut digest = [0u8; 32];
                digest[..8].copy_from_slice(&(i as u64).to_le_bytes());
                let mut key = base_key;
                key.ino = i as u64 + 10;
                cache.insert_leaf_entry(
                    rel.clone(),
                    LeafSeen {
                        key,
                        digest,
                        seen: seen_stamp,
                    },
                    false,
                );
                cache.tree.set_leaf(&rel, digest);
                prior_leaves.insert(rel, digest);
            }
        }
        cache.scope_seen = Some(scope.clone());
        let prior_root = cache.overlay_root().unwrap();
        eprintln!(
            "setup: leaves={} dirs={} elapsed={:?}",
            cache.leaves.len(),
            cache.dirs.len(),
            t_setup.elapsed()
        );

        let med = |mut xs: Vec<Duration>| -> Duration {
            xs.sort();
            xs[xs.len() / 2]
        };

        // 1. Mutate 1 leaf, then measure leaf_delta_plan (fast O(moved) + fallback lock hold) and full leaf_delta.
        let hot = PathBuf::from("year=2026/month=12/25-04-sess-08000/tasks/card-05.md");
        let new_digest = [0xABu8; 32];
        cache.overlay_leaf(&hot, new_digest).unwrap();
        let _ = cache.overlay_root().unwrap();

        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let plan = cache.leaf_delta_plan(Some(&prior_root), &prior_leaves);
            samples.push(t.elapsed());
            assert!(matches!(plan, LeafDeltaPlan::Ready(ref m) if m.len() == 1));
        }
        eprintln!(
            "holder=leaf_delta_plan(325k,1-move)   median={:?}",
            med(samples)
        );

        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let plan = cache.leaf_delta_plan(None, &prior_leaves);
            samples.push(t.elapsed());
            assert!(matches!(plan, LeafDeltaPlan::Fallback(_)));
            drop(plan);
        }
        eprintln!(
            "holder=leaf_delta_plan(325k,fallback) median={:?}",
            med(samples)
        );

        let mut samples = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            let moves = cache.leaf_delta(&prior_leaves);
            samples.push(t.elapsed());
            assert_eq!(moves.len(), 1);
        }
        eprintln!(
            "holder=leaf_delta_full(325k,1-move)   median={:?}",
            med(samples)
        );

        // 2. backstop_snapshot(&root)
        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let snap = cache.backstop_snapshot(&root).unwrap();
            samples.push(t.elapsed());
            std::hint::black_box(&snap);
            drop(snap);
        }
        eprintln!(
            "holder=backstop_snapshot(325k)        median={:?}",
            med(samples)
        );

        // 3. prepare_root_sweep(&root, scope)
        let mut samples = Vec::new();
        for _ in 0..20 {
            let sc = scope.clone();
            let t = Instant::now();
            let prep = cache.prepare_root_sweep(&root, sc);
            samples.push(t.elapsed());
            drop(prep);
        }
        eprintln!(
            "holder=prepare_root_sweep(325k)       median={:?}",
            med(samples)
        );

        // 4. try_commit_root_sweep_deferred (1 moved, old dirs dropped off-lock)
        let mut samples = Vec::new();
        for iter in 0..10u8 {
            let sc = scope.clone();
            let prep = cache.prepare_root_sweep(&root, sc);
            let out = RootSweepOutput {
                instance_id: prep.instance_id,
                sweep_start_seq: prep.sweep_start_seq,
                started_order: prep.started_order,
                finished_order: crate::ObservationOrder::now(),
                observe_seq: prep.observe_seq,
                membership_seq: prep.membership_seq,
                mut_seq: prep.mut_seq,
                prefix_seq: prep.prefix_seq,
                out_of_scope_seq: prep.out_of_scope_seq,
                losses_at_start: prep.losses_at_start,
                scope: prep.scope,
                calibration: prep.calibration,
                fresh_dirs: prep.dirs,
                listings: 0,
                member_stats: N_LEAVES as u64,
                reads: 1,
                watermark_rereads: 0,
                suspect_reads: 0,
                fenced_reads: 0,
                vanished: Vec::new(),
                moved: vec![(
                    hot.clone(),
                    LeafSeen {
                        key: base_key,
                        digest: [iter.wrapping_add(1); 32],
                        seen: seen_stamp,
                    },
                )],
                scope_held: true,
                guard: prep.guard,
            };
            let t = Instant::now();
            let (res, cleanup) = cache.try_commit_root_sweep_deferred(out).unwrap();
            samples.push(t.elapsed());
            assert!(matches!(res, SweepCommit::Committed(_)));
            drop(cleanup);
        }
        eprintln!(
            "holder=try_commit_root_sweep(1-move)  median={:?}",
            med(samples)
        );

        // 5. checkpoint::prepare(&mut cache, &id)
        let id = crate::checkpoint::SaveIdentity {
            workspace: root.0.clone(),
            journal_instance: "test".to_owned(),
            journal_seq: 1,
        };
        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let snap = crate::checkpoint::prepare(&mut cache, &id).unwrap();
            samples.push(t.elapsed());
            std::hint::black_box(&snap);
            drop(snap);
        }
        eprintln!(
            "holder=checkpoint::prepare(325k)      median={:?}",
            med(samples)
        );

        // 6. leaves_snapshot() (O(1) lock hold for ring::memo_observation / restore_parsed_prior)
        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let snap = cache.leaves_snapshot();
            samples.push(t.elapsed());
            assert_eq!(snap.len(), N_LEAVES);
            drop(snap);
        }
        eprintln!(
            "holder=leaves_snapshot(325k)          median={:?}",
            med(samples)
        );

        // 7. heap_bytes() (O(1) lock hold for floor_census at registry.rs:2057)
        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let bytes = cache.heap_bytes();
            samples.push(t.elapsed());
            assert!(bytes > 0);
        }
        eprintln!(
            "holder=heap_bytes(325k)               median={:?}",
            med(samples)
        );

        // 8. overlay_membership(scope) (same rules / version bump fast path)
        let mut samples = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let _ = cache.overlay_membership(scope.clone()).unwrap();
            samples.push(t.elapsed());
        }
        eprintln!(
            "holder=overlay_membership(325k,same)  median={:?}",
            med(samples)
        );

        // 9. overlay_leaf + overlay_root fast-path baseline
        let mut samples = Vec::new();
        for i in 0..50u8 {
            let t = Instant::now();
            let _ = cache.overlay_leaf(&hot, [i.wrapping_add(10); 32]).unwrap();
            let _ = cache.overlay_root().unwrap();
            samples.push(t.elapsed());
        }
        eprintln!(
            "holder=overlay_leaf+root(1-move)      median={:?}",
            med(samples)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn leaf_delta_plan_matches_full_leaf_delta_across_all_scenarios() {
        use crate::LeafDeltaPlan;

        let (_tmp, root) = workspace(&[
            ("a.md", b"# A v1\n".as_slice()),
            ("b.md", b"# B v1\n".as_slice()),
            ("drafts/x.md", b"# X v1\n".as_slice()),
        ]);
        let mut cache = DomainCache::new();
        let r0 = cache.root(&root).unwrap();
        let leaves0 = cache.leaf_digests();

        // 1. Add, edit, remove, and round-trip A -> B -> A.
        let edited_a = model::leaf_digest(b"# A v2\n");
        let added_c = model::leaf_digest(b"# C v1\n");
        let temp_b = model::leaf_digest(b"# B tmp\n");
        let orig_b = leaves0[Path::new("b.md")];
        cache.overlay_leaf(Path::new("a.md"), edited_a).unwrap();
        cache.overlay_leaf(Path::new("c.md"), added_c).unwrap();
        cache.overlay_remove(Path::new("drafts/x.md")).unwrap();
        // Round-trip b.md back to original digest: must emit nothing for b.md.
        cache.overlay_leaf(Path::new("b.md"), temp_b).unwrap();
        cache.overlay_leaf(Path::new("b.md"), orig_b).unwrap();
        let r1 = cache.overlay_root().unwrap();

        // Two concurrent builds from r0: reading must never drain the log.
        let plan_a = cache.leaf_delta_plan(Some(&r0), &leaves0);
        let plan_b = cache.leaf_delta_plan(Some(&r0), &leaves0);
        assert!(matches!(plan_a, LeafDeltaPlan::Ready(_)));
        assert!(matches!(plan_b, LeafDeltaPlan::Ready(_)));
        let want1 = cache.leaf_delta(&leaves0);
        assert_eq!(plan_a.into_moves(&leaves0), want1);
        assert_eq!(plan_b.into_moves(&leaves0), want1);
        let leaves1 = cache.leaf_digests();

        // 2. Missed events recovered by an unlocked floor sweep.
        std::fs::write(root.0.join("missed.md"), b"# Missed\n").unwrap();
        std::fs::remove_file(root.0.join("a.md")).unwrap();
        std::fs::write(root.0.join("c.md"), b"# C v1\n").unwrap();
        std::fs::remove_file(root.0.join("drafts/x.md")).unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        let out = prep.run(&root).unwrap();
        let (committed, _cleanup) = cache.try_commit_root_sweep_deferred(out).unwrap();
        let r2 = match committed {
            crate::SweepCommit::Committed(r) => r,
            crate::SweepCommit::Retry => panic!("sweep must commit"),
        };
        let plan_sweep = cache.leaf_delta_plan(Some(&r1), &leaves1);
        assert!(matches!(plan_sweep, LeafDeltaPlan::Ready(_)));
        assert_eq!(plan_sweep.into_moves(&leaves1), cache.leaf_delta(&leaves1));
        let leaves2 = cache.leaf_digests();

        // 3. Config move (overlay_membership narrowing + floor sweep widening).
        let ignores_b = "---\nignore:\n  - \"b.md\"\n---\n";
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(root.0.join("meridian/domain.md"), ignores_b).unwrap();
        let narrowed = crate::domain::Scope::markdown(ignores_b);
        cache.overlay_membership(narrowed).unwrap();
        let r3 = cache.overlay_root().unwrap();
        let plan_narrow = cache.leaf_delta_plan(Some(&r2), &leaves2);
        assert!(matches!(plan_narrow, LeafDeltaPlan::Ready(_)));
        assert_eq!(plan_narrow.into_moves(&leaves2), cache.leaf_delta(&leaves2));
        let leaves3 = cache.leaf_digests();

        std::fs::write(root.0.join("meridian/domain.md"), "# All\n").unwrap();
        let widened_scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, widened_scope);
        let out = prep.run(&root).unwrap();
        let _ = cache.try_commit_root_sweep(out).unwrap();
        let plan_widen = cache.leaf_delta_plan(Some(&r3), &leaves3);
        assert!(matches!(plan_widen, LeafDeltaPlan::Ready(_)));
        assert_eq!(plan_widen.into_moves(&leaves3), cache.leaf_delta(&leaves3));

        // 4. Diverged build (S2/F2): prior holds a divergent root/leaves not served
        //    by the memo while the file reverted on disk. Exact-root lookup misses
        //    and falls back to full off-lock leaf_delta, recovering the mover.
        let mut diverged_leaves = cache.leaf_digests();
        diverged_leaves.insert(
            PathBuf::from("b.md"),
            model::leaf_digest(b"# Diverged D2\n"),
        );
        let diverged_root = model::MerkleRoot(
            "b3:0000000000000000000000000000000000000000000000000000000000000001".to_owned(),
        );
        let plan_div = cache.leaf_delta_plan(Some(&diverged_root), &diverged_leaves);
        assert!(matches!(plan_div, LeafDeltaPlan::Fallback(_)));
        assert_eq!(
            plan_div.into_moves(&diverged_leaves),
            cache.leaf_delta(&diverged_leaves)
        );

        // 5. Restored drawer prior (since_root = None) falls back cleanly.
        let plan_none = cache.leaf_delta_plan(None, &leaves0);
        assert!(matches!(plan_none, LeafDeltaPlan::Fallback(_)));
        assert_eq!(plan_none.into_moves(&leaves0), cache.leaf_delta(&leaves0));

        // 6. Memo swap / re-baseline (new DomainCache instance): r0 is unknown on
        //    fresh instance -> falls back cleanly and matches full leaf_delta.
        let mut swapped = DomainCache::new();
        let _ = swapped.root(&root).unwrap();
        let plan_swap = swapped.leaf_delta_plan(Some(&r0), &leaves0);
        assert!(matches!(plan_swap, LeafDeltaPlan::Fallback(_)));
        assert_eq!(plan_swap.into_moves(&leaves0), swapped.leaf_delta(&leaves0));

        // 7. Log overflow past LEAF_LOG_CAP evicts old seq -> falls back cleanly;
        //    a fresh root recorded after overflow hits Ready again.
        let before_overflow = cache.overlay_root().unwrap();
        let before_leaves = cache.leaf_digests();
        for i in 0..=(crate::LEAF_LOG_CAP + 4) {
            let p = PathBuf::from(format!("burst/f-{}.md", i % 2));
            let d = model::leaf_digest(format!("v{i}").as_bytes());
            cache.overlay_leaf(&p, d).unwrap();
        }
        let after_overflow = cache.overlay_root().unwrap();
        let after_leaves = cache.leaf_digests();
        let plan_evicted = cache.leaf_delta_plan(Some(&before_overflow), &before_leaves);
        assert!(matches!(plan_evicted, LeafDeltaPlan::Fallback(_)));
        assert_eq!(
            plan_evicted.into_moves(&before_leaves),
            cache.leaf_delta(&before_leaves)
        );
        cache
            .overlay_leaf(Path::new("post.md"), model::leaf_digest(b"# Post\n"))
            .unwrap();
        let plan_post = cache.leaf_delta_plan(Some(&after_overflow), &after_leaves);
        assert!(matches!(plan_post, LeafDeltaPlan::Ready(_)));
        assert_eq!(
            plan_post.into_moves(&after_leaves),
            cache.leaf_delta(&after_leaves)
        );
    }

    #[test]
    fn domain_fold_and_snapshots_end_when_caller_leaves() {
        use std::io;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = WorkspaceRoot(tmp.path().to_path_buf());
        for i in 0..80 {
            let dir = root.0.join(format!("d{}", i / 20));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{i}.md")), format!("# F{i}\n")).unwrap();
        }
        std::fs::create_dir_all(root.0.join(".hidden")).unwrap();
        std::fs::write(root.0.join(".hidden/x.md"), "# Hidden\n").unwrap();
        let domain = crate::domain::Domain::load(&root).unwrap();
        let rels = crate::hash_domain(&root, &domain).unwrap();
        assert_eq!(rels.len(), 80);

        let _watch = crate::caller::watch(|| Some(crate::caller::Gone::Left));
        assert_eq!(
            crate::domain_fold(&root).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted,
            "domain_fold must stop when its caller left"
        );
        assert_eq!(
            crate::hash_domain(&root, &domain).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted,
            "hash_domain / walk_domain_dir must stop when its caller left"
        );
        assert_eq!(
            crate::domain_snapshot(&root).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted,
            "domain_snapshot must stop when its caller left"
        );
        assert_eq!(
            crate::digest_members(&root, &rels, 0).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted,
            "parallel digest_members must stop when its caller left"
        );
        assert_eq!(
            crate::read_and_digest_members(&root, &rels, 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted,
            "parallel read_and_digest_members must stop when its caller left"
        );
        assert_eq!(
            crate::excluded_markdown(&root).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted,
            "excluded_markdown must stop when its caller left"
        );
        let leaf_refs: Vec<(&[u8], [u8; 32])> = rels
            .iter()
            .map(|rel| (crate::hash_name(rel), [0u8; 32]))
            .collect();
        assert_eq!(
            crate::try_served_root(&leaf_refs, domain.version())
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted,
            "try_served_root must stop when its caller left"
        );
    }

    /// Review row 5: a dropped first sweep retains its settled, fence-clean
    /// reads without publishing a baseline, so the next caller reads only the
    /// remaining members (and still picks up edits/deletes among retained ones).
    #[test]
    fn retained_unobserved_reads_avoid_rereading_and_stay_exact() {
        let files: Vec<(String, Vec<u8>)> = (0..10)
            .map(|i| (format!("f{i:02}.md"), format!("# File {i}\n").into_bytes()))
            .collect();
        let borrowed: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let (_tmp, root) = workspace(&borrowed);
        // Settle stamps past a ms-class filesystem granule so retained reads
        // clear `stable::racy`.
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        let trust = cache.trust_context(&root);
        let seen = trust.record_seen();
        assert!(seen.is_some(), "workspace fixture calibrates a watermark");

        // Simulate a dropped first sweep that finished reading the first 6
        // members before its caller closed the connection.
        let mut partial_moved = Vec::new();
        for (rel_str, bytes) in &files[..6] {
            let rel = PathBuf::from(rel_str);
            let key = StatKey::of_path(&root.0.join(&rel)).unwrap().unwrap();
            partial_moved.push((
                rel,
                LeafSeen {
                    key,
                    digest: model::leaf_digest(bytes),
                    seen,
                },
            ));
        }
        cache.retain_partial_leaves(partial_moved);
        assert!(
            cache.overlay_root().is_err(),
            "retained partial reads must never publish a baseline"
        );
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "memo stays untrusted until a full sweep lands"
        );

        // Edit one retained file (size changes so StatKey moves immediately)
        // and remove another before the next sweep.
        std::fs::write(root.0.join("f01.md"), b"# File 1 edited\n").unwrap();
        std::fs::remove_file(root.0.join("f02.md")).unwrap();

        let root_after = cache.root(&root).unwrap();
        // 4 unread files (f06..f09) + 1 edited retained file (f01) = 5 reads,
        // NOT all 9 remaining files.
        assert_eq!(
            cache.leaves_read(),
            5,
            "second sweep should skip the 4 unchanged retained files"
        );
        assert_eq!(
            root_after,
            crate::domain_snapshot(&root).unwrap().1,
            "final root must match a fresh disk snapshot"
        );
    }

    /// Review row 5 (end-to-end through `caller::watch`): a first unlocked
    /// sweep aborted mid-read by `Gone::Left` returns `PartialSweep` across
    /// workers; retaining it keeps those reads for the next caller.
    #[test]
    fn dropped_first_sweep_via_caller_watch_retains_reads_for_next_caller() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let files: Vec<(String, Vec<u8>)> = (0..80)
            .map(|i| (format!("f{i:03}.md"), format!("# File {i}\n").into_bytes()))
            .collect();
        let borrowed: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let (_tmp, root) = workspace(&borrowed);
        // Settle stamps past a ms-class filesystem granule so retained reads
        // clear `stable::racy`.
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        // `walk_tree` (1 dir) + `member_identities` (80 stats) ask ~81 times
        // before `read_movers` starts; flipping to `Gone::Left` at check 110
        // lets ~29 member reads finish across workers before aborting.
        let looks = AtomicUsize::new(0);
        let outcome = {
            let _watch = crate::caller::watch_every(std::time::Duration::ZERO, move || {
                (looks.fetch_add(1, Ordering::Relaxed) >= 110).then_some(crate::caller::Gone::Left)
            });
            prep.run_retaining(&root)
        };
        let (err, partial) = outcome.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
        let partial = partial.expect("first sweep read members before caller left");
        let kept = partial
            .moved
            .iter()
            .filter(|(_, e)| e.seen.is_some())
            .count();
        assert!(kept > 0 && kept < 80, "expected partial reads, got {kept}");
        cache.retain_unobserved_reads(partial);
        assert!(cache.overlay_root().is_err(), "still no baseline");

        let reads_before = cache.leaves_read();
        let root_after = cache.root(&root).unwrap();
        let second_reads = cache.leaves_read() - reads_before;
        assert!(
            second_reads <= (80 - kept) as u64,
            "second sweep re-read retained files: second={second_reads}, kept={kept}"
        );
        assert_eq!(root_after, crate::domain_snapshot(&root).unwrap().1);
    }

    /// PR #695 R2 (seq-gating `PartialSweep` / `retain_unobserved_reads`):
    /// (1) an aborted warm/cold sweep whose reads were taken BEFORE
    /// `invalidate_for_reobserve` must NOT re-insert transient pre-rollback
    /// leaves into `self.leaves` once `scope_seen` is cleared;
    /// (2) an aborted cold sweep across a concurrent `note_concurrent_membership`
    /// must likewise be discarded rather than retaining reads taken under a
    /// superseded membership generation.
    #[test]
    fn retain_unobserved_reads_discards_partial_sweep_after_invalidation_or_seq_move() {
        // Case 1: warm sweep reads transient D2 and aborts with Gone::Left;
        // rollback runs invalidate_for_reobserve (clearing scope_seen and
        // bumping observe_seq/membership_seq/mut_seq). retain_unobserved_reads
        // must discard partial.moved so phantom D2 never re-enters self.leaves.
        {
            let files: Vec<(String, Vec<u8>)> = (0..80)
                .map(|i| (format!("f{i:02}.md"), format!("# File {i}\n").into_bytes()))
                .collect();
            let borrowed: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            let (_tmp, root) = workspace(&borrowed);
            std::thread::sleep(std::time::Duration::from_millis(30));

            let mut cache = DomainCache::new();
            let _ = cache.root(&root).unwrap();

            // Write transient D2 on f00.md..f19.md; settle past granule so
            // the aborted sweep stamps `seen: Some(...)` on f00.md before aborting.
            let d2 = b"# Transient D2\n";
            for i in 0..20 {
                std::fs::write(root.0.join(format!("f{i:02}.md")), d2).unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(30));

            let scope = crate::domain::Scope::load(&root).unwrap();
            let prep = cache.prepare_root_sweep(&root, scope);
            let outcome = {
                let looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let _watch = crate::caller::watch_every(std::time::Duration::ZERO, move || {
                    (looks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 90)
                        .then_some(crate::caller::Gone::Left)
                });
                prep.run_retaining(&root)
            };
            let (err, partial) = outcome.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
            let partial = partial.expect("aborted sweep must carry partial reads including f00.md");
            assert!(
                partial
                    .moved
                    .iter()
                    .any(|(p, e)| p == Path::new("f00.md") && e.seen.is_some()),
                "aborted sweep must have read settled f00.md = D2"
            );

            // Rollback restores D1 on disk and invalidates cache.
            for (rel_str, bytes) in &files[..20] {
                std::fs::write(root.0.join(rel_str), bytes).unwrap();
            }
            cache.invalidate_for_reobserve(&[Path::new("f00.md")]);
            assert!(cache.leaf_digest(Path::new("f00.md")).is_none());

            // Now the aborted sweep returns its PartialSweep.
            cache.retain_unobserved_reads(partial);
            assert!(
                cache.leaf_digest(Path::new("f00.md")).is_none(),
                "retain_unobserved_reads must discard PartialSweep after invalidate_for_reobserve"
            );
        }

        // Case 2: cold sweep reads members and aborts with Gone::Left after a
        // concurrent `note_concurrent_membership` bumped membership_seq/mut_seq.
        {
            let files: Vec<(String, Vec<u8>)> = (0..80)
                .map(|i| (format!("f{i:02}.md"), format!("# File {i}\n").into_bytes()))
                .collect();
            let borrowed: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            let (_tmp, root) = workspace(&borrowed);
            std::thread::sleep(std::time::Duration::from_millis(30));

            let mut cache = DomainCache::new();
            let scope = crate::domain::Scope::load(&root).unwrap();
            let prep = cache.prepare_root_sweep(&root, scope);
            let outcome = {
                let looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let _watch = crate::caller::watch_every(std::time::Duration::ZERO, move || {
                    (looks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 110)
                        .then_some(crate::caller::Gone::Left)
                });
                prep.run_retaining(&root)
            };
            let (err, partial) = outcome.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
            let partial = partial.expect("cold sweep must carry partial reads");

            cache.note_concurrent_membership();
            cache.retain_unobserved_reads(partial);
            assert!(
                cache.leaves.is_empty(),
                "retain_unobserved_reads must discard cold PartialSweep after note_concurrent_membership"
            );
        }
    }

    #[test]
    fn chain_root_records_ahead_paths_for_root_moves_plan_and_leaf_delta_plan() {
        use super::{LeafDeltaPlan, RootMovesPlan};
        let (_tmp, root) = workspace(&[
            ("a.md", b"# A v0\n"),
            ("b.md", b"# B v0\n"),
            ("c.md", b"# C v0\n"),
            ("d.md", b"# D v0\n"),
        ]);
        let mut cache = DomainCache::new();
        let _ = cache.root(&root).unwrap();
        let leaves_at_mark = cache.leaf_digests();
        cache.mark_overlay_moves();

        // Outside edit (b.md), add (born.md), and remove (c.md) land while
        // the overlay journal is open, then own write overlays a.md.
        let b1 = model::leaf_digest(b"# B v1\n");
        let born1 = model::leaf_digest(b"# Born\n");
        let a1 = model::leaf_digest(b"# A v1\n");
        cache.absorb_leaf(Path::new("b.md"), b1).unwrap();
        cache.absorb_leaf(Path::new("born.md"), born1).unwrap();
        cache.absorb_remove(Path::new("c.md")).unwrap();
        cache.overlay_leaf(Path::new("a.md"), a1).unwrap();

        let served = cache.overlay_root().unwrap();
        let chain = cache.chain_root().unwrap();
        assert_ne!(chain, served);

        // Leaves that actually fold to `chain`: leaves_at_mark with only a.md = a1.
        let mut leaves_at_chain = leaves_at_mark;
        leaves_at_chain.insert(PathBuf::from("a.md"), a1);

        // One more outside edit lands after chain_root() folded.
        let d1 = model::leaf_digest(b"# D v1\n");
        cache.absorb_leaf(Path::new("d.md"), d1).unwrap();

        // Both root_moves_plan and leaf_delta_plan must stay Ready (not Fallback)
        // and include all 3 ahead paths + the 1 later path.
        match cache.root_moves_plan(&chain) {
            RootMovesPlan::Ready(moves) => {
                let moves: std::collections::BTreeMap<_, _> = moves.into_iter().collect();
                assert_eq!(moves.get(Path::new("b.md")), Some(&Some(b1)));
                assert_eq!(moves.get(Path::new("born.md")), Some(&Some(born1)));
                assert_eq!(moves.get(Path::new("c.md")), Some(&None));
                assert_eq!(moves.get(Path::new("d.md")), Some(&Some(d1)));
                assert_eq!(moves.len(), 4);
            }
            RootMovesPlan::Fallback(_) => {
                panic!("expected Ready after chain_root(), got Fallback");
            }
        }
        match cache.leaf_delta_plan(Some(&chain), &leaves_at_chain) {
            LeafDeltaPlan::Ready(moves) => {
                assert_eq!(moves, cache.leaf_delta(&leaves_at_chain));
            }
            LeafDeltaPlan::Fallback(_) => {
                panic!("expected Ready leaf_delta_plan after chain_root(), got Fallback");
            }
        }

        // After a bulk reset, the recorded chain root must safely fall back.
        cache.reset_leaf_log();
        assert!(matches!(
            cache.root_moves_plan(&chain),
            RootMovesPlan::Fallback(_)
        ));
    }

    /// Round 5 Row 2: a touch or equal rewrite of a retained leaf during the
    /// next first sweep must not bump `mut_seq` without a baseline and force
    /// `try_commit_root_sweep` to discard the whole sweep as `Retry`.
    #[test]
    fn touch_or_equal_rewrite_of_retained_leaf_does_not_drop_first_sweep() {
        let (_tmp, root) = workspace(&[("f00.md", b"# Zero\n"), ("f01.md", b"# One\n")]);
        // Settle stamps past a ms-class filesystem granule.
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        let trust = cache.trust_context(&root);
        let seen = trust.record_seen();
        assert!(seen.is_some());
        let rel = PathBuf::from("f00.md");
        let key = StatKey::of_path(&root.0.join(&rel)).unwrap().unwrap();
        let digest = model::leaf_digest(b"# Zero\n");
        cache.retain_partial_leaves(vec![(rel.clone(), LeafSeen { key, digest, seen })]);

        // No baseline has landed yet, so `fold_at` must not expose retained
        // leaves as observed baseline state.
        assert_eq!(cache.fold_at(&rel), Ok(crate::resident::ScopeFold::Absent));

        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        let out = prep.run(&root).unwrap();

        // Even if a caller calls `note_concurrent_path` while no baseline has
        // landed, the first sweep must commit instead of answering `Retry`.
        cache.note_concurrent_path(&rel);
        let committed = cache.try_commit_root_sweep(out).unwrap();
        match committed {
            crate::SweepCommit::Committed(root_after) => {
                assert_eq!(
                    cache.leaves_read(),
                    1,
                    "only the unretained file should be read on the first sweep"
                );
                assert_eq!(root_after, crate::domain_snapshot(&root).unwrap().1);
            }
            crate::SweepCommit::Retry => {
                panic!(
                    "first sweep was dropped as Retry after equal-rewrite touch on retained leaf"
                )
            }
        }
    }

    #[test]
    fn moving_root_bounded_bails_before_reading_movers() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        for i in 0..8 {
            std::fs::write(root.0.join(format!("p{i}.md")), format!("# Page {i}\n")).unwrap();
        }
        let mut cache = DomainCache::new();
        let first = cache.moving_root(&root).unwrap();
        assert_eq!(cache.leaves_read(), 8);

        // Mutate 5 files with a bound of 3: moving_root_bounded must bail
        // BEFORE reading a single mover's bytes and leave the memo intact.
        for i in 0..5 {
            std::fs::write(
                root.0.join(format!("p{i}.md")),
                format!("# Page {i} updated with extra bytes\n"),
            )
            .unwrap();
        }
        let reads_before = cache.leaves_read();
        let bounded = cache.moving_root_bounded(&root, 3).unwrap();
        assert!(bounded.is_none(), "expected None when 5 > 3 movers changed");
        assert_eq!(
            cache.leaves_read(),
            reads_before,
            "moving_root_bounded must bail before reading any mover's bytes"
        );
        assert_eq!(cache.overlay_root().unwrap(), first);

        // With a bound of 5, all 5 movers are read and the root advances.
        let within = cache.moving_root_bounded(&root, 5).unwrap();
        assert!(within.is_some());
        assert_ne!(within.unwrap(), first);
        assert_eq!(cache.leaves_read(), reads_before + 5);
    }

    /// PR #711 R1 P0: a pre-`S2` `WriteDoor` overlay retained while an
    /// overlapping sweep `S1` keeps `active_sweeps >= 1` must NOT bleed its
    /// `WriteDoor` kind onto a post-`S2` `FeedEcho` (`note_concurrent_path`)
    /// and cause `S2` to drop fresher disk bytes and commit a torn `Trusted`
    /// root.
    #[test]
    fn pr711_r1_p0_pre_sweep_write_door_plus_post_sweep_feed_echo_retries() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# b1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // S1 keeps active_sweeps == 1 so RecentOverlays::paths is retained across S2's start.
        let scope1 = crate::domain::Scope::load(&root).unwrap();
        let _s1 = cache.prepare_root_sweep(&root, scope1);

        // WriteDoor writes a.md = v2 BEFORE S2 starts.
        let v2 = b"# v2\n";
        let v2_digest = model::leaf_digest(v2);
        std::fs::write(dir.path().join("a.md"), v2).unwrap();
        cache.overlay_leaf(Path::new("a.md"), v2_digest).unwrap();

        // S2 starts after the WriteDoor; disk advances to (a=v3, b=b2) and S2 reads both.
        let scope2 = crate::domain::Scope::load(&root).unwrap();
        let prep2 = cache.prepare_root_sweep(&root, scope2);
        std::fs::write(dir.path().join("a.md"), b"# v3 newer\n").unwrap();
        std::fs::write(dir.path().join("b.md"), b"# b2 newer\n").unwrap();
        let out2 = prep2.run(&root).unwrap();

        // FeedEcho of W's earlier v2 arrives DURING S2.
        cache.note_concurrent_path(Path::new("a.md"));

        // S2 must Retry rather than treating the post-S2 FeedEcho as a post-S2 WriteDoor
        // and committing torn (a=v2, b=b2) as Trusted.
        let commit = cache.try_commit_root_sweep(out2).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "post-S2 FeedEcho must not inherit pre-S2 WriteDoor kind and commit torn root: got {commit:?}"
        );
    }

    /// PR #711 R1/R2 P1: when `plan_sweep_skip` returns a non-`None`
    /// `SweepPrefixLoss` (e.g. `OverlappedLook`), `try_commit_root_sweep_deferred`
    /// must clear `served` and `served_mirror` and leave
    /// `committed_sweep_start_seq` / `committed_sweep_order` unchanged so
    /// fast-path named reads and sibling sweeps never adopt the unverified commit.
    #[test]
    fn pr711_r1_p1_overlapped_look_clears_served_mirror_and_holds_committed_sweep_seq() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let mirror = cache.served_mirror();
        assert!(
            mirror.read().unwrap().is_some(),
            "baseline root populates served_mirror"
        );
        let committed_seq_before = cache.committed_sweep_start_seq;
        let committed_order_before = cache.committed_sweep_order;

        let look_started = crate::ObservationOrder::now();
        std::fs::write(dir.path().join("d/overlap.md"), "# overlap\n").unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        let look_finished = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(matches!(commit, crate::SweepCommit::Committed(_)));
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "OverlappedLook must mark memo Untrusted"
        );
        assert!(
            cache.served.is_none(),
            "OverlappedLook must clear cache.served"
        );
        assert!(
            mirror.read().unwrap().is_none(),
            "OverlappedLook must clear served_mirror"
        );
        assert_eq!(
            cache.committed_sweep_start_seq, committed_seq_before,
            "OverlappedLook must not advance committed_sweep_start_seq"
        );
        assert_eq!(
            cache.committed_sweep_order, committed_order_before,
            "OverlappedLook must not advance committed_sweep_order"
        );
    }

    /// Guard for the §6.4 suppressed-prefix carve-out: a standalone `FeedAbsorb`
    /// landing AFTER `note_concurrent_prefix("d")` (`seq > prefix.at_mut_seq`)
    /// is not covered by the earlier prefix check and must still force `Retry`
    /// when an in-flight sweep reads fresher disk bytes.
    #[test]
    fn pr711_post_prefix_standalone_feed_absorb_still_retries_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);

        // Post-sweep prefix note on "d" records at_mut_seq before the later absorb.
        cache.note_concurrent_prefix(Path::new("d"));

        // Later standalone FeedAbsorb on d/a.md = v2 (seq > prefix.at_mut_seq),
        // then disk advances to v3 before sweep reads d/a.md.
        let v2_digest = model::leaf_digest(b"# v2\n");
        cache.absorb_leaf(Path::new("d/a.md"), v2_digest).unwrap();
        std::fs::write(dir.path().join("d/a.md"), b"# v3 fresher\n").unwrap();
        let out = prep.run(&root).unwrap();

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "post-prefix standalone FeedAbsorb with seq > at_mut_seq must still Retry: got {commit:?}"
        );
    }

    /// PR #711 R2 P0 #1: in the order `S_start < A_start < A_read(a=v2) <
    /// disk_write(a=v3, b=b2) < S_read(a=v3, b=b2) < A_commit(absorb a=v2 +
    /// note_concurrent_prefix_window(d, A_start, A_finish)) < S_commit`,
    /// `covered_at(feed_absorb)` must NOT exempt `d/a.md` from `plan_sweep_skip`'s
    /// digest-disagreement retry, and `S.finished_order >= A_start` must not
    /// suppress `d`. Both the digest-mismatch (`v3 != v2`) and ABA (`v1 -> v2 -> v1`)
    /// variants must return `SweepCommit::Retry`.
    #[test]
    fn pr711_r2_p0_prefix_covered_feed_absorb_with_fresher_sweep_retries() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# b1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // Variant A (digest mismatch): S_start < A_start < A_read(v2) < disk(v3,b2) < S_read < A_commit < S_commit.
        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);

        let a_start = crate::ObservationOrder::now();
        let v2_digest = model::leaf_digest(b"# v2 stale\n");

        std::fs::write(dir.path().join("d/a.md"), b"# v3 fresher\n").unwrap();
        std::fs::write(dir.path().join("b.md"), b"# b2 newer\n").unwrap();
        let out = prep.run(&root).unwrap();

        cache.absorb_leaf(Path::new("d/a.md"), v2_digest).unwrap();
        let a_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), a_start, a_finish);

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "prefix-covered FeedAbsorb must not bypass digest disagreement when sweep read fresher v3: got {commit:?}"
        );

        // Variant B (ABA unseen): reset baseline to (v1, b1); A reads v2, disk bounces back to v1 + b2,
        // S reads (v1 unchanged, b2 moved), A commits absorb(v2) + prefix window -> must Retry.
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# b1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        cache.root(&root).unwrap();

        let scope2 = crate::domain::Scope::load(&root).unwrap();
        let prep2 = cache.prepare_root_sweep(&root, scope2);

        let aba_start = crate::ObservationOrder::now();
        std::fs::write(dir.path().join("b.md"), b"# b2 newer\n").unwrap();
        let out2 = prep2.run(&root).unwrap();
        assert!(
            !out2.moved.iter().any(|(p, _)| p == Path::new("d/a.md")),
            "ABA variant requires d/a.md unchanged in sweep output"
        );

        cache.absorb_leaf(Path::new("d/a.md"), v2_digest).unwrap();
        let aba_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), aba_start, aba_finish);

        let commit2 = cache.try_commit_root_sweep(out2).unwrap();
        assert!(
            matches!(commit2, crate::SweepCommit::Retry),
            "overlapping prefix-covered ABA FeedAbsorb must Retry instead of committing torn Trusted root: got {commit2:?}"
        );
    }

    /// PR #711 R2 P0 #2: an uncovered post-prefix `FeedEcho` (`feed_echo > at_mut_seq`)
    /// on a path that earlier had a prefix-covered `FeedAbsorb` must NOT be masked by
    /// the nested `if !covered_at(entry.feed_absorb)` branch in `recent_overlays_since`.
    #[test]
    fn pr711_r2_p0_post_prefix_uncovered_feed_echo_not_masked_by_covered_absorb() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# b1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // Sweep S runs and reads (d/a.md = v2, b.md = b2) before prefix apply A starts.
        let scope = crate::domain::Scope::load(&root).unwrap();
        std::fs::write(dir.path().join("d/a.md"), b"# v2 during sweep\n").unwrap();
        std::fs::write(dir.path().join("b.md"), b"# b2 newer\n").unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();

        // Strictly post-S prefix apply absorbs d/a.md = v1_alt and covers it with prefix "d".
        let a_start = crate::ObservationOrder::now();
        let v1_alt = model::leaf_digest(b"# v1_alt\n");
        cache.absorb_leaf(Path::new("d/a.md"), v1_alt).unwrap();
        let a_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), a_start, a_finish);

        // Later uncovered post-prefix FeedEcho on d/a.md (feed_echo > prefix.at_mut_seq).
        cache.note_concurrent_path(Path::new("d/a.md"));

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "post-prefix uncovered FeedEcho must not be masked by earlier prefix-covered FeedAbsorb: got {commit:?}"
        );
    }

    /// PR #711 R2 P1 #3a: an unseen/ABA concurrent `FeedAbsorb` must return
    /// `SweepCommit::Retry` instead of `SweepCommit::Committed(root)` so callers
    /// never return a torn ABA root directly without checking `guard_currency()`.
    #[test]
    fn pr711_r2_p1_unseen_feed_absorb_retries_instead_of_committing_aba_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# b1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let committed_seq_before = cache.committed_sweep_start_seq;
        let committed_order_before = cache.committed_sweep_order;

        let scope = crate::domain::Scope::load(&root).unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        assert!(out.moved.is_empty() && out.vanished.is_empty());

        let aba_digest = model::leaf_digest(b"# v2 aba\n");
        cache.absorb_leaf(Path::new("a.md"), aba_digest).unwrap();

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "unseen/ABA FeedAbsorb must return SweepCommit::Retry instead of Committed: got {commit:?}"
        );
        assert_eq!(cache.committed_sweep_start_seq, committed_seq_before);
        assert_eq!(cache.committed_sweep_order, committed_order_before);
    }

    /// PR #711 R2 P1 #3b: `served_fold` (called by `overlay_root()`) must NOT
    /// repopulate `self.served` or `*self.served_mirror` while
    /// `guard_currency() != GuardCurrency::Trusted`, and must restore
    /// `served_mirror` once a clean observation re-establishes `Trusted`.
    #[test]
    fn pr711_r2_p1_served_fold_keeps_served_mirror_none_while_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();
        let mirror = cache.served_mirror();
        assert!(mirror.read().unwrap().is_some());

        // Trigger OverlappedLook so commit clears served/served_mirror and marks Untrusted.
        let look_started = crate::ObservationOrder::now();
        std::fs::write(dir.path().join("d/overlap.md"), "# overlap\n").unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        let look_finished = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), look_started, look_finished);

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(matches!(commit, crate::SweepCommit::Committed(_)));
        assert!(matches!(
            cache.guard_currency(),
            stable::GuardCurrency::Untrusted { .. }
        ));
        assert!(cache.served.is_none());
        assert!(mirror.read().unwrap().is_none());

        // Calling overlay_root() (-> served_fold) while Untrusted must still return
        // the computed root without repopulating cache.served or served_mirror.
        let _ = cache.overlay_root().unwrap();
        assert!(
            cache.served.is_none(),
            "served_fold must not cache cache.served while Untrusted"
        );
        assert!(
            mirror.read().unwrap().is_none(),
            "served_fold must not repopulate served_mirror while Untrusted"
        );

        // A clean observation restores Trusted and repopulates served_mirror.
        let clean_root = cache.root(&root).unwrap();
        assert!(matches!(
            cache.guard_currency(),
            stable::GuardCurrency::Trusted
        ));
        assert_eq!(mirror.read().unwrap().as_ref(), Some(&clean_root));
    }

    /// Merging a narrower prefix window `[T2, T3]` into an earlier overlapping
    /// `[T0, T4]` window must keep `started_at = min(T0, T2) = T0` so a sweep
    /// prepared at `T1` (`T0 <= T1 < T2`) stays overlapped rather than suppressed.
    #[test]
    fn pr711_r2_prefix_window_merge_preserves_earliest_started_at() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        let t0 = crate::ObservationOrder::now();
        let scope = crate::domain::Scope::load(&root).unwrap();
        std::fs::write(dir.path().join("d/newer.md"), "# newer\n").unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        let t2 = crate::ObservationOrder::now();
        let t3 = crate::ObservationOrder::now();
        let t4 = crate::ObservationOrder::now();

        cache.note_concurrent_prefix_window(Path::new("d"), t0, t4);
        cache.note_concurrent_prefix_window(Path::new("d"), t2, t3);

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(matches!(commit, crate::SweepCommit::Committed(_)));
        assert!(
            matches!(
                cache.guard_currency(),
                stable::GuardCurrency::Untrusted { .. }
            ),
            "merged prefix window must keep T0 overlap (Untrusted), not rewrite into T2 suppress"
        );
        assert!(
            cache.fold_at(Path::new("d/newer.md")).is_ok(),
            "sweep's newer read under overlapped prefix must not be suppressed"
        );
    }

    /// Strictly post-sweep prefix removal (`sweep.finished_order < a_start`,
    /// `start_mut_seq < feed_absorb <= at_mut_seq`, §6.4 `gone`) commits at
    /// once as `Trusted` even when the sweep had the removed file in
    /// `out.moved`, while an earlier standalone `FeedAbsorb` (`<= start_mut_seq`)
    /// is never retroactively covered and still returns `SweepCommit::Retry`.
    #[test]
    fn pr711_r2_strictly_post_sweep_prefix_commits_while_earlier_standalone_absorb_retries() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/kept.md"), "k\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // Case 1: rewrite d/kept.md so sweep puts it in out.moved; AFTER sweep
        // finishes disk reads, a strictly post-sweep prefix apply removes it.
        std::fs::write(dir.path().join("d/kept.md"), "k2\n").unwrap();
        let scope = crate::domain::Scope::load(&root).unwrap();
        let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();
        assert!(
            out.moved.iter().any(|(p, _)| p == Path::new("d/kept.md")),
            "sweep must have d/kept.md in out.moved"
        );

        let a_start = crate::ObservationOrder::now();
        let mut_seq_before = cache.mutation_seqs().2;
        std::fs::remove_dir_all(dir.path().join("d")).unwrap();
        cache.absorb_remove(Path::new("d/kept.md")).unwrap();
        let a_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window_since(
            Path::new("d"),
            a_start,
            a_finish,
            mut_seq_before,
        );

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Committed(_)),
            "strictly post-sweep prefix removal must commit at once: got {commit:?}"
        );
        assert!(matches!(
            cache.guard_currency(),
            stable::GuardCurrency::Trusted
        ));
        assert!(cache.leaf_digest(Path::new("d/kept.md")).is_none());

        // Case 2: earlier standalone FeedAbsorb on d/a.md = v2 while sweep read
        // fresher v3, followed by a strictly post-sweep prefix apply on "d"
        // whose start_mut_seq > standalone absorb's seq -> must still Retry!
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        cache.root(&root).unwrap();

        let scope2 = crate::domain::Scope::load(&root).unwrap();
        let prep2 = cache.prepare_root_sweep(&root, scope2);
        std::fs::write(dir.path().join("d/a.md"), b"# v3 fresher\n").unwrap();
        let out2 = prep2.run(&root).unwrap();

        // Earlier standalone FeedAbsorb with stale v2 BEFORE prefix apply starts.
        cache
            .absorb_leaf(Path::new("d/a.md"), model::leaf_digest(b"# v2 stale\n"))
            .unwrap();

        // Later strictly post-sweep prefix apply on "d" captures mut_seq_before
        // AFTER the standalone absorb.
        let p_start = crate::ObservationOrder::now();
        let p_mut_before = cache.mutation_seqs().2;
        let p_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window_since(Path::new("d"), p_start, p_finish, p_mut_before);

        let commit2 = cache.try_commit_root_sweep(out2).unwrap();
        assert!(
            matches!(commit2, crate::SweepCommit::Retry),
            "earlier standalone FeedAbsorb must not be retroactively covered by later post-sweep prefix: got {commit2:?}"
        );
    }

    #[test]
    fn r3_p0_disjoint_prefix_windows_do_not_convex_hull_demote_post_sweep_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // Slow S1 keeps recent_overlays.prefixes alive across disjoint observations on "d".
        let scope1 = crate::domain::Scope::load(&root).unwrap();
        let _prep_s1 = cache.prepare_root_sweep(&root, scope1);

        // Earlier prefix observation [T1, T5] on "d".
        let t1 = crate::ObservationOrder::now();
        let t5 = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), t1, t5);

        // d/new.md created at T5.5; S2 scans [T6, T7] and reads d/new.md.
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/new.md"), "# New\n").unwrap();
        let scope2 = crate::domain::Scope::load(&root).unwrap();
        let out_s2 = cache.prepare_root_sweep(&root, scope2).run(&root).unwrap();
        assert!(
            out_s2.moved.iter().any(|(p, _)| p == Path::new("d/new.md")),
            "S2 must have read d/new.md"
        );

        // At T8 > T7: rm -rf d and record strictly post-S2 prefix window [T8, T9].
        let t8 = crate::ObservationOrder::now();
        let mut_before = cache.mutation_seqs().2;
        std::fs::remove_dir_all(dir.path().join("d")).unwrap();
        let t9 = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window_since(Path::new("d"), t8, t9, mut_before);

        let commit = cache.try_commit_root_sweep(out_s2).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Committed(_)),
            "S2 must commit: got {commit:?}"
        );
        assert!(
            cache.leaf_digest(Path::new("d/new.md")).is_none(),
            "S2 must suppress d and never resurrect deleted d/new.md"
        );
        assert!(
            matches!(cache.guard_currency(), stable::GuardCurrency::Trusted),
            "disjoint pre-S2 [T1,T5] must not merge into post-S2 [T8,T9] and demote S2 to Untrusted"
        );
    }

    #[test]
    fn r3_p0_overlapping_unwatched_look_does_not_demote_post_sweep_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/new.md"), "# New\n").unwrap();

        // S starts at T0, unwatched look L starts at T0.5, S finishes reading d/new.md at T1.
        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep_s = cache.prepare_root_sweep(&root, scope);
        let t_look_start = crate::ObservationOrder::now();
        let out_s = prep_s.run(&root).unwrap();
        assert!(
            out_s.moved.iter().any(|(p, _)| p == Path::new("d/new.md")),
            "S must have read d/new.md"
        );

        // Strictly post-S rm -rf d records [T2, T3].
        let t_rm_start = crate::ObservationOrder::now();
        let mut_before = cache.mutation_seqs().2;
        std::fs::remove_dir_all(dir.path().join("d")).unwrap();
        let t_rm_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window_since(
            Path::new("d"),
            t_rm_start,
            t_rm_finish,
            mut_before,
        );

        // Overlapping unwatched look L finishes at T4 and notes [T0.5, T4].
        let t_look_finish = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), t_look_start, t_look_finish);

        let commit = cache.try_commit_root_sweep(out_s).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Committed(_)),
            "S must commit: got {commit:?}"
        );
        assert!(
            cache.leaf_digest(Path::new("d/new.md")).is_none(),
            "overlapping unwatched look L must never demote strictly post-S removal and resurrect d/new.md"
        );
    }

    #[test]
    fn r3_p1_mutation_free_prefix_note_does_not_cover_earlier_standalone_absorb() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        std::fs::write(dir.path().join("d/a.md"), "# v3 fresher\n").unwrap();
        let out = prep.run(&root).unwrap();

        // Overlapped standalone FeedAbsorb (no post-S started_order) with stale v2.
        cache
            .absorb_leaf(Path::new("d/a.md"), model::leaf_digest(b"# v2 stale\n"))
            .unwrap();

        // Strictly post-sweep mutation-free prefix note (UnwatchedLooked::note_prefixes path).
        let t_post1 = crate::ObservationOrder::now();
        let t_post2 = crate::ObservationOrder::now();
        cache.note_concurrent_prefix_window(Path::new("d"), t_post1, t_post2);

        let commit = cache.try_commit_root_sweep(out).unwrap();
        assert!(
            matches!(commit, crate::SweepCommit::Retry),
            "mutation-free note_concurrent_prefix_window must not retroactively cover earlier standalone FeedAbsorb: got {commit:?}"
        );
    }

    #[test]
    fn r3_p1_two_prefix_applies_around_standalone_absorb_keep_independent_spans() {
        // Case A: unrelated mutation between two strictly post-sweep prefix applies
        // must not drop coverage of prefix apply #1's removed leaf.
        {
            let dir = tempfile::tempdir().unwrap();
            let root = WorkspaceRoot(dir.path().to_path_buf());
            std::fs::create_dir_all(dir.path().join("d")).unwrap();
            std::fs::write(dir.path().join("d/kept1.md"), "# k1\n").unwrap();
            std::fs::write(dir.path().join("d/kept2.md"), "# k2\n").unwrap();
            std::fs::write(dir.path().join("other.md"), "# o1\n").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));

            let mut cache = DomainCache::new();
            cache.root(&root).unwrap();

            let scope = crate::domain::Scope::load(&root).unwrap();
            let out = cache.prepare_root_sweep(&root, scope).run(&root).unwrap();

            // Post-sweep prefix apply #1 removes d/kept1.md (unseen by S -> relies on covered_at).
            let t1_start = crate::ObservationOrder::now();
            let mut1_before = cache.mutation_seqs().2;
            cache.absorb_remove(Path::new("d/kept1.md")).unwrap();
            let t1_finish = crate::ObservationOrder::now();
            cache.note_concurrent_prefix_window_since(
                Path::new("d"),
                t1_start,
                t1_finish,
                mut1_before,
            );

            // Intervening unrelated write-door overlay bumps mut_seq.
            cache
                .overlay_leaf(Path::new("other.md"), model::leaf_digest(b"# o2\n"))
                .unwrap();

            // Post-sweep prefix apply #2 removes d/kept2.md.
            let t2_start = crate::ObservationOrder::now();
            let mut2_before = cache.mutation_seqs().2;
            cache.absorb_remove(Path::new("d/kept2.md")).unwrap();
            let t2_finish = crate::ObservationOrder::now();
            cache.note_concurrent_prefix_window_since(
                Path::new("d"),
                t2_start,
                t2_finish,
                mut2_before,
            );

            let commit = cache.try_commit_root_sweep(out).unwrap();
            assert!(
                matches!(commit, crate::SweepCommit::Committed(_)),
                "Case A: second prefix apply must not drop coverage of first prefix apply's span: got {commit:?}"
            );
        }

        // Case B: prefix apply #1, then standalone FeedAbsorb on d/a.md = v2_stale (while S read v3),
        // then mutation-free note_concurrent_prefix_window on "d" must not swallow standalone d/a.md.
        {
            let dir = tempfile::tempdir().unwrap();
            let root = WorkspaceRoot(dir.path().to_path_buf());
            std::fs::create_dir_all(dir.path().join("d")).unwrap();
            std::fs::write(dir.path().join("d/a.md"), "# v1\n").unwrap();
            std::fs::write(dir.path().join("d/kept1.md"), "# k1\n").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));

            let mut cache = DomainCache::new();
            cache.root(&root).unwrap();

            let scope = crate::domain::Scope::load(&root).unwrap();
            let prep = cache.prepare_root_sweep(&root, scope);
            std::fs::write(dir.path().join("d/a.md"), "# v3 fresher\n").unwrap();
            let out = prep.run(&root).unwrap();

            let t1_start = crate::ObservationOrder::now();
            let mut1_before = cache.mutation_seqs().2;
            cache.absorb_remove(Path::new("d/kept1.md")).unwrap();
            let t1_finish = crate::ObservationOrder::now();
            cache.note_concurrent_prefix_window_since(
                Path::new("d"),
                t1_start,
                t1_finish,
                mut1_before,
            );

            // Standalone stale FeedAbsorb lands after prefix apply #1.
            cache
                .absorb_leaf(Path::new("d/a.md"), model::leaf_digest(b"# v2 stale\n"))
                .unwrap();

            // Mutation-free prefix note lands after standalone FeedAbsorb.
            let t2_start = crate::ObservationOrder::now();
            let t2_finish = crate::ObservationOrder::now();
            cache.note_concurrent_prefix_window(Path::new("d"), t2_start, t2_finish);

            let commit = cache.try_commit_root_sweep(out).unwrap();
            assert!(
                matches!(commit, crate::SweepCommit::Retry),
                "Case B: mutation-free prefix note after standalone FeedAbsorb must not swallow standalone into prior span: got {commit:?}"
            );
        }
    }

    #[test]
    fn watcher_incremental_heap_bytes_matches_full_walk() {
        use crate::{PreparedBaseline, Watcher, entries_heap};

        let root = WorkspaceRoot(PathBuf::from("/tmp/watcher-heap-test"));
        let mut watcher = Watcher::new(root.clone());
        let expected = |w: &Watcher| {
            let Watcher {
                _root: r, baseline, ..
            } = w;
            r.0.capacity() + baseline.as_ref().map_or(0, entries_heap)
        };
        assert_eq!(watcher.heap_bytes(), expected(&watcher));

        let mut initial = PreparedBaseline::default();
        for i in 0..32 {
            initial.insert_memory(
                format!("dir/page-{i:03}.md"),
                model::bytes::SharedBytes::from(format!("# Page {i}\n").into_bytes()),
            );
        }
        let _ = watcher.replace(initial);
        assert_eq!(watcher.heap_bytes(), expected(&watcher));

        // Advance: replace one with a key that has extra String capacity, add one, remove two.
        let mut movers = PreparedBaseline::default();
        let mut oversized_key = String::with_capacity(256);
        oversized_key.push_str("dir/page-005.md");
        movers.insert_memory(
            oversized_key,
            model::bytes::SharedBytes::from(vec![b'x'; 512]),
        );
        movers.insert_memory(
            "dir/new-page.md".into(),
            model::bytes::SharedBytes::from(vec![b'y'; 128]),
        );
        let retired = watcher.advance(
            movers,
            &[
                "dir/page-000.md".into(),
                "dir/page-010.md".into(),
                "dir/missing.md".into(),
            ],
        );
        assert_eq!(retired.0.len(), 3);
        assert_eq!(watcher.heap_bytes(), expected(&watcher));
    }

    #[test]
    fn r4_p1_unlocked_apply_does_not_mark_floor_sweep_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        assert!(!cache.sweep_in_flight());
        assert!(!cache.floor_sweep_in_flight());

        let snap = cache.begin_unlocked_apply();
        assert!(cache.sweep_in_flight());
        assert!(
            !cache.floor_sweep_in_flight(),
            "begin_unlocked_apply must not set floor_sweep_in_flight"
        );
        let _ = cache.finish_unlocked_paths_apply(snap);
        assert!(!cache.sweep_in_flight());
        assert!(!cache.floor_sweep_in_flight());

        let scope = crate::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        assert!(cache.sweep_in_flight());
        assert!(cache.floor_sweep_in_flight());

        // R5 P1: adopt_from_rebaseline must carry active_floor_sweeps so
        // floor_sweep_in_flight stays true across a rebaseline swap.
        let mut rebuilt = DomainCache::new();
        rebuilt.adopt_from_rebaseline(&mut cache, crate::ObservationOrder::now(), false);
        assert!(
            rebuilt.floor_sweep_in_flight(),
            "adopt_from_rebaseline must preserve active_floor_sweeps"
        );
        drop(prep);
        assert!(!rebuilt.floor_sweep_in_flight());
        assert!(!cache.sweep_in_flight());
        assert!(!cache.floor_sweep_in_flight());
    }

    /// PR #711 R7 P1: sibling-sweep `observe_seq` retry must NOT set
    /// `retry_from_feed_overlap`, while a `plan_sweep_skip` feed-overlap retry
    /// MUST set `retry_from_feed_overlap` so `DeferFeedAbsorbGuard` only arms
    /// on genuine feed-overlap retries.
    #[test]
    fn r7_p1_retry_from_feed_overlap_distinguishes_sibling_sweep_from_feed_overlap() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "# A v1\n").unwrap();
        let root = WorkspaceRoot(dir.path().to_path_buf());
        let mut cache = DomainCache::new();
        cache.root(&root).unwrap();

        // (1) Sibling sweep bounce: sweep1 (older) and sweep2 (newer) prepare on
        // the same observe_seq; sweep1 commits first, so sweep2 retries on
        // `self.observe_seq != out.observe_seq` with `retry_from_feed_overlap == false`.
        let scope1 = crate::domain::Scope::load(&root).unwrap();
        let prep1 = cache.prepare_root_sweep(&root, scope1);
        let scope2 = crate::domain::Scope::load(&root).unwrap();
        let prep2 = cache.prepare_root_sweep(&root, scope2);
        let out1 = prep1.run(&root).unwrap();
        let out2 = prep2.run(&root).unwrap();
        let (c1, cl1) = cache.try_commit_root_sweep_deferred(out1).unwrap();
        assert!(matches!(c1, crate::SweepCommit::Committed(_)));
        assert!(!cl1.retry_from_feed_overlap());
        let (c2, cl2) = cache.try_commit_root_sweep_deferred(out2).unwrap();
        assert!(matches!(c2, crate::SweepCommit::Retry));
        assert!(
            !cl2.retry_from_feed_overlap(),
            "sibling sweep observe_seq bounce must not set retry_from_feed_overlap"
        );

        // (2) Feed-overlap retry: sweep prepares, an overlapping feed absorb
        // (started before the sweep finishes) lands while the sweep runs on
        // stale bytes -> plan_sweep_skip returns None -> Retry with
        // `retry_from_feed_overlap == true`.
        let scope3 = crate::domain::Scope::load(&root).unwrap();
        let prep3 = cache.prepare_root_sweep(&root, scope3);
        let absorb_started = crate::ObservationOrder::now();
        let out3 = prep3.run(&root).unwrap();
        let v2 = b"# A v2\n";
        std::fs::write(dir.path().join("a.md"), v2).unwrap();
        cache
            .absorb_leaf_at(Path::new("a.md"), model::leaf_digest(v2), absorb_started)
            .unwrap();
        let (c3, cl3) = cache.try_commit_root_sweep_deferred(out3).unwrap();
        assert!(matches!(c3, crate::SweepCommit::Retry));
        assert!(
            cl3.retry_from_feed_overlap(),
            "plan_sweep_skip feed-overlap retry must set retry_from_feed_overlap"
        );
    }

    #[test]
    fn update_corpus_with_parallel_matches_serial_and_returns_lowest_error() {
        use crate::{
            CorpusPrior, LeafMove, WorkspaceRoot, update_corpus_with, update_corpus_with_parallel,
        };
        use std::io;
        use std::path::PathBuf;
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot(tmp.path().to_path_buf());
        let mut moves: Vec<LeafMove> = Vec::new();
        for i in 0..48 {
            let rel = PathBuf::from(format!("dir/page-{i:03}.md"));
            let full = tmp.path().join(&rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            let text = if i == 15 {
                // Invalid UTF-8 member
                std::fs::write(&full, b"\xff\xfeinvalid").unwrap();
                moves.push((rel, Some(model::leaf_digest(b"\xff\xfeinvalid"))));
                continue;
            } else {
                format!("---\naliases: [al-{}, shared-al]\n---\n# Page {i}\n", i % 5)
            };
            std::fs::write(&full, &text).unwrap();
            moves.push((rel, Some(model::leaf_digest(text.as_bytes()))));
        }
        // Vanished mover in the planned list
        moves.push((PathBuf::from("dir/vanished.md"), Some([0x11; 32])));
        moves.sort_by(|a, b| a.0.cmp(&b.0));

        let empty_docs = model::Docs::new();
        let empty_unserved = std::collections::BTreeMap::new();
        let empty_leaves = model::Leaves::new();
        let empty_index = Arc::new(model::CorpusIndex::new());
        let prior = CorpusPrior {
            docs: &empty_docs,
            unserved: &empty_unserved,
            leaves: &empty_leaves,
            index: Some(&empty_index),
        };

        let serial = update_corpus_with(&root, &prior, &moves, None, |_, doc| Ok(Arc::new(doc)))
            .expect("serial cold build");
        let parallel =
            update_corpus_with_parallel(&root, &prior, &moves, None, |_, doc, digest| {
                assert_eq!(model::leaf_digest(doc.raw.as_bytes()), digest);
                Ok(Arc::new(doc))
            })
            .expect("parallel cold build");

        assert_eq!(parallel.root, serial.root);
        assert_eq!(parallel.leaves, serial.leaves);
        assert_eq!(parallel.unserved, serial.unserved);
        assert_eq!(parallel.index, serial.index);
        assert_eq!(parallel.parsed, serial.parsed);
        assert_eq!(parallel.touched, serial.touched);
        assert_eq!(parallel.docs.len(), serial.docs.len());

        // Incremental parallel pass (>= 16 movers) on non-empty prior must match serial too.
        let mut inc_moves: Vec<LeafMove> = Vec::new();
        for i in 0..20 {
            let rel = PathBuf::from(format!("dir/page-{i:03}.md"));
            if i == 15 {
                // Remove invalid UTF-8 member
                std::fs::remove_file(tmp.path().join(&rel)).unwrap();
                inc_moves.push((rel, None));
            } else {
                let text = format!("---\naliases: [updated-{i}]\n---\n# Updated {i}\n");
                std::fs::write(tmp.path().join(&rel), &text).unwrap();
                inc_moves.push((rel, Some(model::leaf_digest(text.as_bytes()))));
            }
        }
        let inc_prior = CorpusPrior {
            docs: &serial.docs,
            unserved: &serial.unserved,
            leaves: &serial.leaves,
            index: Some(&serial.index),
        };
        let inc_serial = update_corpus_with(&root, &inc_prior, &inc_moves, None, |_, doc| {
            Ok(Arc::new(doc))
        })
        .expect("serial incremental");
        let inc_parallel =
            update_corpus_with_parallel(&root, &inc_prior, &inc_moves, None, |_, doc, digest| {
                assert_eq!(model::leaf_digest(doc.raw.as_bytes()), digest);
                Ok(Arc::new(doc))
            })
            .expect("parallel incremental");
        assert_eq!(inc_parallel.root, inc_serial.root);
        assert_eq!(inc_parallel.leaves, inc_serial.leaves);
        assert_eq!(inc_parallel.unserved, inc_serial.unserved);
        assert_eq!(inc_parallel.index, inc_serial.index);

        // Lowest-index publish failure wins deterministically when multiple indices fail.
        let err = update_corpus_with_parallel(&root, &prior, &moves, None, |rel, doc, _| {
            if rel == "dir/page-005.md" {
                return Err(io::Error::other("fail-005"));
            }
            if rel == "dir/page-030.md" {
                return Err(io::Error::other("fail-030"));
            }
            Ok(Arc::new(doc))
        })
        .expect_err("lowest-index error must be returned");
        assert!(
            err.to_string().contains("fail-005"),
            "expected lowest-index fail-005, got: {err}"
        );
    }
}
