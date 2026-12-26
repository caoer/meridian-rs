//! Directory listings that outlive the walk that made them, and the one
//! parallel walk that reuses them.
//!
//! A directory's own `mtime`/`ctime` move when an entry is created, removed or
//! renamed inside it, so an unmoved directory still has the entries it had
//! last time: one `stat` stands in for a `read_dir`. It says nothing about
//! the content of the files in it. Three walks run on this: the md memo's
//! sweep ([`crate::DomainCache`], merkle-spec §6.2), the `.base` membership
//! walk and the link fallback index (`base-projection.md` §7). The memo keeps
//! the listings; the other two take a copy ([`Listings`]) and check each one
//! as the sweep does. The `.canvas` walk runs on it too, with none.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::StatKey;
use crate::cow_map::{CowMap, HeapCost};
use crate::stable::{FsStamp, TrustCtx};

/// The remembered listings: each directory's [`StatKey`] at enumeration
/// time, the observation watermark of that record (`None` = spoiled — a
/// same-quantum entry change would be invisible to the key compare, exactly
/// the leaf memo's racy window), and the entry set it held then.
pub(crate) type DirMemo = CowMap<PathBuf, DirSeen>;

/// One remembered directory listing with its trust record (see [`DirMemo`]).
#[derive(Debug, Clone)]
pub(crate) struct DirSeen {
    pub(crate) key: StatKey,
    pub(crate) seen: Option<FsStamp>,
    /// Shared with every scan that reuses this listing ([`scan_dir`]).
    pub(crate) entries: Arc<[DirEntryKind]>,
}

impl HeapCost for DirSeen {
    fn heap_cost(&self) -> usize {
        let DirSeen {
            key: _,
            seen: _,
            entries,
        } = self;
        entries.iter().fold(
            model::allocation::arc_dyn_bytes(&**entries),
            |bytes, entry| {
                let DirEntryKind {
                    name,
                    is_dir: _,
                    is_file: _,
                    is_symlink: _,
                } = entry;
                bytes.saturating_add(name.capacity())
            },
        )
    }
}

/// One remembered directory entry: its name and its `read_dir` file type — the
/// only facts a walk takes from an enumeration, so remembering them is
/// remembering the listing.
///
/// All three flags are kept because `read_dir`'s type is `lstat`-shaped: a
/// symlink is neither `is_dir` nor `is_file`, and the domain walk descends
/// only the first and admits only the second. Deriving one from another would
/// quietly start following symlinks into the hash domain. `is_symlink` is
/// what lets the GUARDED observation (`DomainCache::observe`) refuse links
/// from remembered listings exactly as the fresh strict walk does — a link's
/// creation or removal moves its directory's own timestamps, so an unmoved
/// listing still carries the truth about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirEntryKind {
    pub(crate) name: std::ffi::OsString,
    pub(crate) is_dir: bool,
    pub(crate) is_file: bool,
    pub(crate) is_symlink: bool,
}

/// The md memo's listings, taken for a walk of a plane beside it
/// ([`crate::DomainCache::kept_listings`]).
#[derive(Debug)]
pub struct Listings {
    memo: DirMemo,
    ignored: Arc<IgnoredListings>,
    trust: TrustCtx,
}

/// The listings of directories the md memo does not descend: the
/// custom-ignored ones, which the link fallback index walks. Whoever keeps
/// that index keeps these beside it.
#[derive(Debug, Default)]
pub struct IgnoredListings(DirMemo);

impl Listings {
    /// No listing at all: the walk enumerates every directory.
    #[must_use]
    pub fn none() -> Listings {
        Listings::new(DirMemo::new(), TrustCtx::untrusted())
    }

    pub(crate) fn new(memo: DirMemo, trust: TrustCtx) -> Listings {
        Listings {
            memo,
            ignored: Arc::default(),
            trust,
        }
    }

    /// These listings, with the ignored directories' beside them.
    #[must_use]
    pub fn with_ignored(self, ignored: Arc<IgnoredListings>) -> Listings {
        Listings { ignored, ..self }
    }

    pub(crate) fn prior(&self) -> Prior<'_> {
        Prior {
            memo: &self.memo,
            ignored: Some(&self.ignored.0),
            trust: self.trust,
        }
    }

    /// What a finished walk listed that the memo does not hold. With no memo
    /// behind the walk there is nothing to keep it beside.
    pub(crate) fn beyond_memo(&self, walked: Vec<(PathBuf, DirSeen)>) -> IgnoredListings {
        if self.memo.iter().next().is_none() {
            return IgnoredListings::default();
        }
        IgnoredListings(
            walked
                .into_iter()
                .filter(|(rel, _)| self.memo.get(rel.as_path()).is_none())
                .collect(),
        )
    }
}

/// The listings one walk may reuse, and the law it trusts them under.
pub(crate) struct Prior<'a> {
    memo: &'a DirMemo,
    ignored: Option<&'a DirMemo>,
    trust: TrustCtx,
}

impl<'a> Prior<'a> {
    pub(crate) fn of(memo: &'a DirMemo, trust: TrustCtx) -> Prior<'a> {
        Prior {
            memo,
            ignored: None,
            trust,
        }
    }

    fn remembered(&self, rel: &Path) -> Option<&DirSeen> {
        self.memo
            .get(rel)
            .or_else(|| self.ignored.and_then(|ignored| ignored.get(rel)))
    }
}

/// What [`crate::walk_extension`] found.
pub(crate) struct Found {
    pub(crate) rels: Vec<PathBuf>,
    /// Every directory listed and every entry identified.
    pub(crate) complete: bool,
    /// Directories listed from disk, as against reused.
    pub(crate) enumerated: u64,
}

/// A finished [`scan_tree`].
pub(crate) struct TreeScan<T> {
    /// What the visitor took from each directory, in directory path order.
    pub(crate) found: Vec<(PathBuf, T)>,
    /// The listing of every directory scanned, in no order. A [`DirMemo`] of
    /// them costs a large tree half a second: only a caller that keeps them
    /// builds one.
    pub(crate) dirs: Vec<(PathBuf, DirSeen)>,
    /// Directories listed from disk (`read_dir`), as against reused.
    pub(crate) enumerated: u64,
    /// The first scan failure. A strict walk stopped there; a lenient one
    /// went on with what could be identified.
    pub(crate) err: Option<io::Error>,
}

/// What a walk makes of a directory or an entry it cannot take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Posture {
    /// Stop at the first failure.
    Strict,
    /// [`Strict`](Self::Strict), but a directory or entry that is gone is one
    /// that left: other writers are landing in the tree.
    Moving,
    /// The walk is not hashed: a directory that will not list reads as
    /// absence, an entry that will not identify is left out, and the scan's
    /// `err` says the walk is partial.
    Lenient,
}

/// Walk the tree at `root`, each directory's listing taken from `prior` when
/// it has not moved. `visit` gets a directory and its entries in name order,
/// and answers what it takes from them and which subdirectories to descend.
///
/// Even fully remembered, a walk pays one directory `stat` per tree node,
/// ~25k serial syscalls at production 2x scale, and the kernel answers eight
/// at once — so every directory is a work item on a shared queue (2–8 scoped
/// workers), termination witnessed by queue-empty-and-none-active. The
/// result is in path order, so collect order — the only thing parallelism
/// changes — is invisible; which error is named when SEVERAL directories
/// fail at once is the one nondeterminism, disclosed in the fuse ledger.
/// Trees with no subdirectories never see a thread.
///
struct WalkShared<T> {
    /// Rel dirs awaiting a scan.
    todo: VecDeque<PathBuf>,
    /// Scans in flight — with `todo`, the termination witness: the walk is
    /// done when the queue is empty AND no worker holds one.
    active: usize,
    found: Vec<(PathBuf, T)>,
    dirs: Vec<(PathBuf, DirSeen)>,
    enumerated: u64,
    err: Option<io::Error>,
    /// Distinct from directory scan `err`: set when `asker.check()` ends the
    /// walk (caller left or daemon stopping), including lenient walks.
    cancelled: Option<io::Error>,
}

impl<T> WalkShared<T> {
    fn take(
        &mut self,
        rel: PathBuf,
        scan: DirScan,
        took: T,
        subdirs: Vec<PathBuf>,
        posture: Posture,
    ) {
        self.enumerated += u64::from(scan.enumerated);
        self.todo.extend(subdirs);
        if let Some(err) = scan.err {
            // The root itself gone is a failure whatever the posture.
            let left = posture == Posture::Moving
                && err.kind() == io::ErrorKind::NotFound
                && !rel.as_os_str().is_empty();
            if !left {
                self.err.get_or_insert(err);
            }
        } else if let Some(key) = scan.key {
            let (seen, entries) = (scan.seen, scan.entries);
            self.dirs
                .push((rel.clone(), DirSeen { key, seen, entries }));
        }
        self.found.push((rel, took));
    }
}

fn scan_parallel<T: Send>(
    walk: WalkShared<T>,
    posture: Posture,
    asker: &crate::caller::Asker,
    scan_one: &(impl Fn(&Path) -> (DirScan, T, Vec<PathBuf>) + Sync),
) -> WalkShared<T> {
    let lenient = posture == Posture::Lenient;
    let shared = Mutex::new(walk);
    let idle = Condvar::new();
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let rel = {
                        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if s.cancelled.is_some() || (s.err.is_some() && !lenient) {
                                return;
                            }
                            if let Some(rel) = s.todo.pop_front() {
                                s.active += 1;
                                break rel;
                            }
                            if s.active == 0 {
                                return; // queue drained and nobody holds a scan
                            }
                            s = idle.wait(s).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    // Caller/stop cancellation aborts lenient walks too as a
                    // distinct error so they never return truncated data.
                    if let Err(gone) = asker.check() {
                        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        s.active -= 1;
                        s.cancelled.get_or_insert(gone);
                        idle.notify_all();
                        return;
                    }
                    let (scan, took, subdirs) = scan_one(&rel);
                    let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    s.active -= 1;
                    if s.cancelled.is_none() {
                        s.take(rel, scan, took, subdirs, posture);
                    }
                    // Every push can wake every sleeper: workers outnumber the
                    // queue's contents at the fringe.
                    idle.notify_all();
                }
            });
        }
    });
    shared.into_inner().unwrap_or_else(PoisonError::into_inner)
}

/// `posture` says what a failure does to the walk. Caller/stop cancellation
/// (`crate::caller::check`) always aborts the walk and returns `Err`, even
/// under [`Posture::Lenient`], so a cancelled walk never returns a truncated
/// snapshot.
pub(crate) fn scan_tree<T: Send>(
    prior: &Prior<'_>,
    root: &Path,
    posture: Posture,
    visit: impl Fn(&Path, &[DirEntryKind]) -> (T, Vec<PathBuf>) + Sync,
) -> io::Result<TreeScan<T>> {
    let asker = crate::caller::asker();
    asker.check()?;

    let lenient = posture == Posture::Lenient;
    let scan_one = |rel: &Path| {
        let scan = scan_dir(prior, root, rel);
        let (took, subdirs) = visit(rel, &scan.entries);
        (scan, took, subdirs)
    };

    let mut walk = WalkShared {
        todo: VecDeque::new(),
        active: 0,
        found: Vec::new(),
        dirs: Vec::new(),
        enumerated: 0,
        err: None,
        cancelled: None,
    };
    // The root's own scan runs serially — flat trees never see a thread.
    let (scan, took, subdirs) = scan_one(Path::new(""));
    walk.take(PathBuf::new(), scan, took, subdirs, posture);

    if !walk.todo.is_empty() && (lenient || walk.err.is_none()) {
        walk = scan_parallel(walk, posture, &asker, &scan_one);
    }

    if let Some(gone) = walk.cancelled {
        return Err(gone);
    }

    // Directories in path order, each one's files in name order: close to the
    // path order the callers sort into, whatever order the workers finished in.
    walk.found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(TreeScan {
        found: walk.found,
        dirs: walk.dirs,
        enumerated: walk.enumerated,
        err: walk.err,
    })
}

/// One directory's scan: its identity, its entries (remembered, or freshly
/// enumerated when the identity moved), and whether an enumeration actually
/// ran — the walk's unit of work.
struct DirScan {
    /// `None` when the directory vanished under the stat (nothing to
    /// remember).
    key: Option<StatKey>,
    /// The watermark this scan's record rides: a reused listing keeps its
    /// original record watermark; a fresh enumeration takes the pass's
    /// ([`TrustCtx::record_seen`] — `None` under the untrusted floor, so a
    /// later pass re-enumerates).
    seen: Option<FsStamp>,
    entries: Arc<[DirEntryKind]>,
    enumerated: bool,
    /// The directory would not identify or list, or an entry would not
    /// identify: `entries` is what could be, and is never remembered.
    err: Option<io::Error>,
}

/// Scan one directory for [`scan_tree`]: `stat` it, take its listing from
/// `prior` when the identity is unmoved AND the §6.2 watermark law clears the
/// record (a directory whose entry set changed in the same stamp quantum as
/// its remembered scan is exactly the leaf memo's racy window — an
/// unmoved-looking key hiding a moved listing), `read_dir` otherwise.
fn scan_dir(prior: &Prior<'_>, root: &Path, rel_dir: &Path) -> DirScan {
    let abs_dir = if rel_dir.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let mut err = None;
    let key = StatKey::of_path(&abs_dir).unwrap_or_else(|e| {
        err = Some(crate::corpus_listing_refusal(
            &e,
            rel_dir,
            "cannot be identified",
        ));
        None
    });
    let trust = prior.trust;
    if let Some(key) = key
        && let Some(seen) = prior
            .remembered(rel_dir)
            .filter(|seen| seen.key == key && trust.trusts(&key, seen.seen))
    {
        return DirScan {
            key: Some(key),
            seen: seen.seen,
            entries: Arc::clone(&seen.entries),
            enumerated: false,
            err: None,
        };
    }
    let mut entries = Vec::new();
    match crate::list_dir(&abs_dir, rel_dir) {
        Err(e) => {
            err.get_or_insert(e);
        }
        Ok(listing) => {
            let mut refuse = |e: &io::Error, rel: &Path, what| {
                err.get_or_insert_with(|| crate::corpus_listing_refusal(e, rel, what));
            };
            for entry in listing {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        refuse(&e, rel_dir, "cannot be listed");
                        continue;
                    }
                };
                match entry.file_type() {
                    Err(e) => refuse(&e, &rel_dir.join(entry.file_name()), "cannot be identified"),
                    Ok(file_type) => entries.push(DirEntryKind {
                        is_dir: file_type.is_dir(),
                        is_file: file_type.is_file(),
                        is_symlink: file_type.is_symlink(),
                        name: entry.file_name(),
                    }),
                }
            }
        }
    }
    // Name order, so the walk hands members out already in path order within
    // their directory and the pass's sort has little left to do.
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    DirScan {
        key,
        seen: trust.record_seen(),
        entries: Arc::from(entries),
        enumerated: true,
        err,
    }
}
