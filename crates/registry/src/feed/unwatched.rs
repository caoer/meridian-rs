//! The directories nobody watches (merkle-spec §6.4, the unwatched subtree).
//!
//! inotify arms one watch per directory, and the kernel can refuse one: the
//! user's watch limit is met, or the directory cannot be listed. An overflow of
//! the event queue can lose a directory's create, and then nobody arms it: the
//! whole root counts as unwatched until it is walked again. A change
//! under such a directory raises no event, so a sighted cookie proves nothing
//! about it. The watcher tells the set of these directories in the event
//! stream itself, and every barrier that sights its cookie then looks at them:
//! it lists and stats what they hold, compares that with its previous look,
//! and hands each difference to the dirty set as an event would have. The
//! rest of the workspace keeps the O(1) proof.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{CookieOutcome, FeedState, RescanCause, WorkspaceFeed, hideable_prefix};

/// How long a barrier leaves between two requests to arm the refused watches
/// again. A request the limit still refuses costs one failed watch.
const REARM_EVERY: Duration = Duration::from_secs(10);

/// How old a file's newest stamp must be, by the filesystem's own clock, for
/// an equal stat to mean equal bytes: above the coarsest stamp a filesystem
/// keeps (2 s, FAT), so no later write can share it. A younger file is handed
/// over again at each look, and the apply re-reads it.
const SETTLED_AFTER_NS: i128 = 2_000_000_000;

/// The unwatched set as the watcher last told it, in [`FeedState`].
#[derive(Debug, Default)]
pub(super) struct Set {
    now: BTreeSet<PathBuf>,
    /// Directories that left the set and still need one look: a change just
    /// before their watch was armed raised nothing. The serial tells a second
    /// departure from the one a look has covered.
    left: BTreeMap<PathBuf, u64>,
    departures: u64,
    /// The looks no memo has been compared with yet
    /// ([`WorkspaceFeed::enter_unlisted`]).
    looked: BTreeMap<PathBuf, Arc<Listing>>,
}

impl Set {
    /// The watcher told its whole set. `true` when the workspace root left it:
    /// no look covers the root, so the caller owes the sweep instead.
    #[must_use]
    pub(super) fn set(&mut self, root: &Path, paths: &[PathBuf]) -> bool {
        let now: BTreeSet<PathBuf> = paths
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .filter(|rel| rel.as_os_str().is_empty() || hideable_prefix(rel))
            .map(Path::to_path_buf)
            .collect();
        let whole = Path::new("");
        let root_left = self.now.contains(whole) && !now.contains(whole);
        for gone in self.now.difference(&now).filter(|rel| *rel != whole) {
            self.departures += 1;
            self.left.insert(gone.clone(), self.departures);
        }
        self.now = now;
        match self.now.first() {
            Some(first) => timing::say!(
                "feed: {} unwatched director{} under {} (first: {:?}) — each barrier looks there",
                self.now.len(),
                if self.now.len() == 1 { "y" } else { "ies" },
                root.display(),
                first.display()
            ),
            None => timing::say!(
                "feed: every directory of {} is watched again",
                root.display()
            ),
        }
        root_left
    }

    /// Whether every one of `paths`, the ones a watch error names, lies in the
    /// set.
    pub(super) fn covers(&self, root: &Path, paths: &[PathBuf]) -> bool {
        !paths.is_empty()
            && paths.iter().all(|path| {
                path.strip_prefix(root)
                    .is_ok_and(|rel| rel.ancestors().any(|above| self.now.contains(above)))
            })
    }

    /// The topmost directories a look owes, and the departures it settles.
    fn owed(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, u64>) {
        let mut topmost: Vec<PathBuf> = Vec::new();
        for rel in self
            .now
            .iter()
            .chain(self.left.keys())
            .collect::<BTreeSet<_>>()
        {
            if !topmost.last().is_some_and(|top| rel.starts_with(top)) {
                topmost.push(rel.clone());
            }
        }
        (topmost, self.left.clone())
    }
}

/// The feed's previous look, and the pace of its requests to the watcher.
#[derive(Debug, Default)]
pub(super) struct Looks {
    last: Mutex<BTreeMap<PathBuf, Arc<Listing>>>,
    /// Looks finished. They run one at a time under `last`, so two more than
    /// a barrier found at its entry means one that began after it.
    finished: AtomicU64,
    asked: Mutex<Option<Instant>>,
    #[cfg(test)]
    rearm_every: Mutex<Option<Duration>>,
}

/// What one unwatched directory held.
#[derive(Debug, Default)]
struct Listing {
    files: BTreeMap<PathBuf, File>,
    /// Directories that refused to be listed or searched.
    shut: BTreeSet<PathBuf>,
}

#[derive(Debug)]
struct File {
    key: fs::StatKey,
    /// An equal key at the next look proves equal bytes.
    settled: bool,
}

impl WorkspaceFeed {
    /// The second half of a barrier whose cookie came back: look at every
    /// directory no watch covers and enter what changed there into the dirty
    /// set, so `Seen` holds for the whole workspace. `sentinel` gives the
    /// filesystem's own time of this barrier.
    ///
    /// The cost is one listing per directory and one stat per file there. When the root itself is one of them
    /// the look would be the floor's sweep, and the barrier answers `Unproven`.
    pub(super) fn look_at_unwatched(&self, workspace: &Path, sentinel: &Path) -> CookieOutcome {
        let entered = self.unwatched.finished.load(Ordering::Acquire);
        if self.lock_state().unwatched.owed().0.is_empty() {
            return CookieOutcome::Seen;
        }
        let looking = timing::op::phase("feed.unwatched");
        let mut last = self
            .unwatched
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.unwatched.finished.load(Ordering::Acquire) < entered + 2 {
            let (owed, departures) = self.lock_state().unwatched.owed();
            if owed.first().is_some_and(|rel| rel.as_os_str().is_empty()) {
                drop(last);
                self.ask_for_watches();
                return CookieOutcome::Unproven;
            }
            let now = std::fs::symlink_metadata(sentinel).ok().map(|m| newest(&m));
            let seen: BTreeMap<PathBuf, Arc<Listing>> = owed
                .into_iter()
                .map(|rel| {
                    let listing = Listing::of(workspace, &rel, now);
                    (rel, Arc::new(listing))
                })
                .collect();
            let mut s = self.lock_state();
            for (rel, listing) in &seen {
                s.enter_look(rel, last.get(rel).map(Arc::as_ref), listing);
                s.unwatched.looked.insert(rel.clone(), Arc::clone(listing));
            }
            s.unwatched
                .left
                .retain(|rel, serial| departures.get(rel) != Some(serial));
            let state = &s.unwatched;
            *last = seen;
            last.retain(|rel, _| state.now.contains(rel) || state.left.contains_key(rel));
            drop(s);
            self.unwatched.finished.fetch_add(1, Ordering::Release);
        }
        drop(last);
        looking.stop();
        self.ask_for_watches();
        if self.lock_state().doubt.is_some() {
            return CookieOutcome::Unproven;
        }
        CookieOutcome::Seen
    }

    /// Enter every member `memo` holds under an unwatched directory that the
    /// latest look did not find there. A write door or a sweep can bring a
    /// member in after one look, and it can be gone before the next: no two
    /// listings differ by it. The caller holds the memo lock and takes next.
    pub(crate) fn enter_unlisted(&self, memo: &fs::DomainCache) {
        let mut s = self.lock_state();
        for (rel, listing) in std::mem::take(&mut s.unwatched.looked) {
            for member in memo.members_under(&rel) {
                if !listing.files.contains_key(&member) {
                    s.insert(&member);
                }
            }
        }
    }

    /// Whether the workspace root itself is unwatched: the watch on it was
    /// refused, or the event queue overflowed and the tree has not been walked
    /// since. Asks for that walk.
    pub(super) fn root_unwatched(&self) -> bool {
        let unwatched = self.lock_state().unwatched.now.contains(Path::new(""));
        if unwatched {
            self.ask_for_watches();
        }
        unwatched
    }

    /// Ask the watcher to arm the refused watches again, at most once per
    /// [`REARM_EVERY`]. It answers through the set it tells next.
    fn ask_for_watches(&self) {
        if self.lock_state().unwatched.now.is_empty() {
            return;
        }
        let every = REARM_EVERY;
        #[cfg(test)]
        let every = self
            .unwatched
            .rearm_every
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or(every);
        let mut asked = self
            .unwatched
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if asked.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        *asked = Some(Instant::now());
        drop(asked);
        self.watcher.rearm_handle().rearm_unwatched();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, FeedState> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Test seam: the pace of the requests to arm refused watches.
    #[cfg(test)]
    pub(crate) fn set_rearm_every(&self, every: Duration) {
        *self
            .unwatched
            .rearm_every
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(every);
    }
}

impl FeedState {
    /// Enter what one look at the unwatched `rel` found: every file that is
    /// new, gone, or not provably the one the previous look saw.
    fn enter_look(&mut self, rel: &Path, before: Option<&Listing>, now: &Listing) {
        // What a kept plane holds here and the look did not find, whether or
        // not an earlier look ever listed it.
        let gone = |path: &str| {
            let path = Path::new(path);
            (path.starts_with(rel) && !now.files.contains_key(path)).then(|| path.to_path_buf())
        };
        let kept = self.base.kept.as_ref();
        let bases: Vec<PathBuf> = kept
            .iter()
            .flat_map(|kept| &kept.value.members)
            .filter_map(|member| gone(&member.path))
            .collect();
        let kept = self.exclusion.kept.as_ref();
        let excluded: Vec<PathBuf> = kept
            .iter()
            .flat_map(|kept| kept.value.paths_under(rel))
            .filter_map(gone)
            .collect();
        for path in &bases {
            self.base.mark_dirty(path);
        }
        for path in &excluded {
            self.exclusion.mark_dirty(path);
        }
        let Some(before) = before else {
            // The first look has nothing to compare with: everything here is
            // suspect, and so is every member the memo still holds under it.
            self.insert_removed_prefix(rel);
            self.base.mark_removed_prefix(rel);
            self.exclusion.mark_removed_prefix(rel);
            for file in now.files.keys() {
                self.enter_unwatched_file(file);
            }
            self.enter_shut(rel, now.shut.iter());
            return;
        };
        for (file, seen) in &now.files {
            let same = before
                .files
                .get(file)
                .is_some_and(|old| old.settled && old.key == seen.key);
            if !same {
                self.enter_unwatched_file(file);
            }
        }
        for file in before.files.keys() {
            if !now.files.contains_key(file) {
                self.enter_unwatched_file(file);
            }
        }
        self.enter_shut(rel, now.shut.difference(&before.shut));
    }

    /// The marks an event on this file would have made.
    fn enter_unwatched_file(&mut self, file: &Path) {
        if super::is_base_candidate(file) {
            self.base.mark_dirty(file);
        }
        self.exclusion.mark_dirty(file);
        self.insert(file);
    }

    /// A directory inside `rel` that newly refuses to be listed is a doubt
    /// only the sweep can settle. `rel` itself told the feed so by its own
    /// event: its parent is watched.
    fn enter_shut<'a>(&mut self, rel: &Path, mut shut: impl Iterator<Item = &'a PathBuf>) {
        if let Some(dir) = shut.find(|dir| *dir != rel) {
            timing::say!(
                "feed: missed-event (unwatched-unlistable) rel={}",
                dir.display()
            );
            self.collapse(RescanCause::MissedEvent);
        }
    }
}

impl Listing {
    /// Everything under `rel` that could matter to a plane, symlinks not
    /// followed. A path that is gone holds nothing.
    fn of(workspace: &Path, rel: &Path, now: Option<i128>) -> Listing {
        let mut listing = Listing::default();
        let mut stack = vec![rel.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(workspace.join(&dir)) {
                Ok(entries) => entries,
                Err(e) if vanished(&e) => continue,
                Err(_) => {
                    listing.shut.insert(dir);
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    listing.shut.insert(dir.clone());
                    break;
                };
                let child = dir.join(entry.file_name());
                if !hideable_prefix(&child) {
                    continue;
                }
                match std::fs::symlink_metadata(entry.path()) {
                    Ok(meta) if meta.is_dir() => stack.push(child),
                    Ok(meta) => {
                        let settled = now.is_some_and(|now| newest(&meta) < now - SETTLED_AFTER_NS);
                        let key = fs::StatKey::of(&meta);
                        listing.files.insert(child, File { key, settled });
                    }
                    Err(e) if vanished(&e) => {}
                    Err(_) => {
                        listing.shut.insert(dir.clone());
                    }
                }
            }
        }
        listing
    }
}

/// The later of a file's data and inode stamps, in nanoseconds.
fn newest(meta: &std::fs::Metadata) -> i128 {
    let ns = |secs: i64, nanos: i64| i128::from(secs) * 1_000_000_000 + i128::from(nanos);
    ns(meta.mtime(), meta.mtime_nsec()).max(ns(meta.ctime(), meta.ctime_nsec()))
}

fn vanished(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}
