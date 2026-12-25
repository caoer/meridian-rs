//! Watcher implementation for the inotify Linux API
//!
//! The inotify API provides a mechanism for monitoring filesystem events.  Inotify can be used to
//! monitor individual files, or to monitor directories.  When a directory is monitored, inotify
//! will return events for the directory itself, and for files inside the directory.

use super::event::*;
use super::{Config, Error, ErrorKind, EventHandler, RecursiveMode, Result, Watcher};
use crate::{bounded, unbounded, BoundSender, Receiver, Sender};
use inotify as inotify_sys;
use inotify_sys::{EventMask, Inotify, WatchDescriptor, WatchMask};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::OsStr;
use std::ops::Bound;
use std::fs::metadata;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use walkdir::WalkDir;

const INOTIFY: mio::Token = mio::Token(0);
const MESSAGE: mio::Token = mio::Token(1);

/// `Event::info()` tag attached on Linux/Android when an `IN_ATTRIB` event on a
/// directory caused the watcher to re-arm a previously unwatched or
/// incompletely-watched subtree before delivery (e.g. `chmod 000/0444 -> 0755`).
// meridian-rs patch: lets `WorkspaceFeed` distinguish a normal metadata change
// on an already-watched walkable directory from a permission transition that
// may have revealed unwatched children.
pub const INOTIFY_REARMED_INFO: &str = "inotify-rearmed";

/// `Event::info()` tag attached on Linux/Android to `MOVED_FROM` / `MOVED_TO`
/// events that carried `IN_ISDIR`.
// meridian-rs patch: lets `WorkspaceFeed` distinguish a directory rename-out
// (which must invalidate cached members under that prefix) from a regular file
// rename (such as atomic `.tmp -> .md` writes).
pub const INOTIFY_DIR_INFO: &str = "inotify-dir";

/// `Event::info()` tag of an `EventKind::Other` event whose paths are the
/// whole current set of unwatched subtrees, topmost directories only: a
/// change inside one raises nothing. Delivered whenever that set changed,
/// ahead of the other events and errors of the same step.
// meridian-rs patch: the set travels in the event stream, so a handler that
// has seen an event has also seen every coverage gap older than it.
pub const INOTIFY_UNWATCHED_INFO: &str = "inotify-unwatched";

// The EventLoop will set up a mio::Poll and use it to wait for the following:
//
// -  messages telling it what to do
//
// -  events telling it that something has happened on one of the watched files.

// meridian-rs patch: the type of `EventLoop::watches`, named for the checks
// that run while the inotify handle is borrowed.
type Watches = BTreeMap<PathBuf, (WatchDescriptor, WatchMask, bool, bool)>;

struct EventLoop {
    running: bool,
    poll: mio::Poll,
    event_loop_waker: Arc<mio::Waker>,
    event_loop_tx: Sender<EventLoopMsg>,
    event_loop_rx: Receiver<EventLoopMsg>,
    inotify: Option<Inotify>,
    event_handler: Box<dyn EventHandler>,
    /// PathBuf -> (WatchDescriptor, WatchMask, is_recursive, is_dir)
    watches: BTreeMap<PathBuf, (WatchDescriptor, WatchMask, bool, bool)>,
    paths: HashMap<WatchDescriptor, PathBuf>,
    // meridian-rs patch: O(1) lock-free watch count mirror of `watches.len()`
    // so daemon status/probes never block on the event loop thread.
    watch_count: Arc<AtomicUsize>,
    /// Watched or encountered directories whose subtree could not be fully
    /// walked or armed (e.g. `chmod 000` or `chmod 0444`, readable but not
    /// searchable). Re-armed when a later `IN_ATTRIB` observes the directory
    /// walkable again.
    // meridian-rs patch: tracks incomplete directory watches across permission
    // transitions so normal `IN_ATTRIB` on healthy directories need not collapse.
    incomplete_watches: BTreeSet<PathBuf>,
    // meridian-rs patch: O(1) lock-free mirror of `incomplete_watches.len()`
    // so daemon status/probes detect post-start watch failures (e.g. ENOSPC).
    incomplete_watch_count: Arc<AtomicUsize>,
    // meridian-rs patch: the unwatched subtrees last told to the handler
    // (`tell_unwatched`), and whether `incomplete_watches` changed since.
    told_unwatched: Vec<PathBuf>,
    unwatched_changed: bool,
    #[cfg(feature = "test-hooks")]
    fail_adds_with_max_watches: Arc<AtomicBool>,
    rename_event: Option<Event>,
    follow_links: bool,
    // meridian-rs patch: skip dot-prefixed subdirectories during recursive
    // watch setup and dynamic directory creation.
    skip_dot_dirs: bool,
}

/// Watcher implementation based on inotify
#[derive(Debug)]
pub struct INotifyWatcher {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
    // meridian-rs patch: lock-free mirrors of `EventLoop::watches.len()` and
    // `EventLoop::incomplete_watches.len()`.
    watch_count: Arc<AtomicUsize>,
    incomplete_watch_count: Arc<AtomicUsize>,
    #[cfg(feature = "test-hooks")]
    fail_adds_with_max_watches: Arc<AtomicBool>,
}

enum EventLoopMsg {
    AddWatch(PathBuf, RecursiveMode, Sender<Result<()>>),
    #[cfg(feature = "test-hooks")]
    AddWatchWithHook(
        PathBuf,
        RecursiveMode,
        Box<dyn FnMut(&Path, usize) + Send>,
        Sender<Result<()>>,
    ),
    RearmNonRecursive(PathBuf, Sender<Result<()>>),
    RearmUnwatched,
    StillWatched(PathBuf, Sender<Result<bool>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    Shutdown,
    Configure(Config, BoundSender<Result<bool>>),
}

/// Clonable handle for bounded, non-panicking non-recursive re-arming on an
/// [`INotifyWatcher`]'s event loop.
// meridian-rs patch: lets `WorkspaceFeed::barrier` re-arm `.meridian/cookies`
// within its own deadline without holding a mutex across unbounded IPC or
// panicking if the event loop thread has exited.
#[derive(Clone, Debug)]
pub struct InotifyRearmHandle {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
}

impl InotifyRearmHandle {
    /// Atomically drop any existing watch for `path` and arm a fresh
    /// non-recursive watch on it, waiting at most `timeout` for the event loop
    /// to reply.
    pub fn rearm_nonrecursive_timeout(
        &self,
        path: &Path,
        timeout: std::time::Duration,
    ) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        let (tx, rx) = unbounded();
        self.channel
            .send(EventLoopMsg::RearmNonRecursive(pb, tx))
            .map_err(|_| {
                Error::io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "inotify event loop stopped",
                ))
            })?;
        self.waker.wake().map_err(Error::io)?;
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(Error::io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "inotify event loop busy past re-arm timeout",
            ))),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "inotify event loop stopped",
                )))
            }
        }
    }

    /// Ask the event loop to arm the unwatched subtrees again
    /// ([`INOTIFY_UNWATCHED_INFO`]). Returns at once; what it armed shows as
    /// the next set told to the handler.
    // meridian-rs patch: the way back once the watch limit has room.
    pub fn rearm_unwatched(&self) {
        if self.channel.send(EventLoopMsg::RearmUnwatched).is_ok() {
            let _ = self.waker.wake();
        }
    }

    /// Whether the watch this watcher holds for `path` is still the kernel's
    /// watch on the inode `path` names now, waiting at most `timeout` for the
    /// event loop to reply. `Ok(false)` when the watcher holds no watch for
    /// `path`, `path` is gone, or `path` names another inode.
    // meridian-rs patch: lets `WorkspaceFeed` tell a replaced workspace root
    // from a live one by kernel watch identity, where an inode number freed
    // by `rm -rf` may already name the next `mkdir`.
    pub fn still_watched_timeout(
        &self,
        path: &Path,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        let (tx, rx) = unbounded();
        self.channel
            .send(EventLoopMsg::StillWatched(path.to_owned(), tx))
            .map_err(|_| {
                Error::io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "inotify event loop stopped",
                ))
            })?;
        self.waker.wake().map_err(Error::io)?;
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(Error::io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "inotify event loop busy past watch probe timeout",
            ))),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "inotify event loop stopped",
                )))
            }
        }
    }
}

// meridian-rs patch: dot-prefixed entry name check (matches fs::domain::dot_segment).
#[inline]
fn is_dot_name(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

// meridian-rs patch: distinguish a genuinely vanished path (`ENOENT` /
// `ENOTDIR`) from an existing path behind an unsearchable ancestor (`EACCES`)
// so transient parent `chmod 000/0444` never swallows watch-arm errors.
fn is_vanished(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR)
    )
}

// meridian-rs patch: probe both read and search permission on `abs` so
// `chmod 0444`/`0470` directories are flagged incomplete even when empty.
// Single `faccessat(..., R_OK | X_OK, AT_EACCESS)` syscall avoids opening and
// listing healthy directories on initial watch and runtime `IN_ATTRIB`,
// falling back to `read_dir` only if `faccessat` is unsupported (`ENOSYS` /
// `EINVAL`) or the path contains an interior NUL.
fn is_walkable_dir(abs: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    if let Ok(c_path) = CString::new(abs.as_os_str().as_bytes()) {
        // SAFETY: `c_path` is a NUL-terminated path string.
        let rc = unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                libc::R_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return true;
        }
        if !matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return false;
        }
    }
    match std::fs::read_dir(abs) {
        Ok(listing) => {
            for entry in listing {
                match entry {
                    Ok(entry) => match std::fs::symlink_metadata(entry.path()) {
                        Ok(_) => return true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return false,
                    },
                    Err(_) => return false,
                }
            }
            true
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

#[inline]
fn add_watch_by_event(
    path: &PathBuf,
    event: &inotify_sys::Event<&OsStr>,
    watches: &Watches,
    add_watches: &mut Vec<PathBuf>,
    skip_dot_dirs: bool,
) {
    if event.mask.contains(EventMask::ISDIR) && armed_by_parent(path, watches, skip_dot_dirs) {
        add_watches.push(path.to_owned());
    }
}

/// Whether a directory at `path` is watched because its parent is, recursively.
#[inline]
fn armed_by_parent(path: &Path, watches: &Watches, skip_dot_dirs: bool) -> bool {
    // meridian-rs patch: do not arm newly created or moved-in dot-prefixed
    // directories when `skip_dot_dirs` is enabled.
    if skip_dot_dirs && path.file_name().is_some_and(is_dot_name) {
        return false;
    }
    path.parent()
        .and_then(|parent| watches.get(parent))
        .is_some_and(|&(_, _, is_recursive, _)| is_recursive)
}

// meridian-rs patch: a directory is noted without a watch too, for the
// records under it (`rewatch_departed`).
#[inline]
fn depart_by_event(
    path: &PathBuf,
    event: &inotify_sys::Event<&OsStr>,
    watches: &Watches,
    departed: &mut Vec<PathBuf>,
) {
    if (event.mask.contains(EventMask::ISDIR) || watches.contains_key(path))
        && !departed.contains(path)
    {
        departed.push(path.to_owned());
    }
}

impl EventLoop {
    pub fn new(
        inotify: Inotify,
        event_handler: Box<dyn EventHandler>,
        follow_links: bool,
        skip_dot_dirs: bool,
    ) -> Result<Self> {
        let (event_loop_tx, event_loop_rx) = unbounded::<EventLoopMsg>();
        let poll = mio::Poll::new()?;

        let event_loop_waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGE)?);

        let inotify_fd = inotify.as_raw_fd();
        let mut evented_inotify = mio::unix::SourceFd(&inotify_fd);
        poll.registry()
            .register(&mut evented_inotify, INOTIFY, mio::Interest::READABLE)?;

        let event_loop = EventLoop {
            running: true,
            poll,
            event_loop_waker,
            event_loop_tx,
            event_loop_rx,
            inotify: Some(inotify),
            event_handler,
            watches: BTreeMap::new(),
            paths: HashMap::new(),
            watch_count: Arc::new(AtomicUsize::new(0)),
            incomplete_watches: BTreeSet::new(),
            incomplete_watch_count: Arc::new(AtomicUsize::new(0)),
            told_unwatched: Vec::new(),
            unwatched_changed: false,
            #[cfg(feature = "test-hooks")]
            fail_adds_with_max_watches: Arc::new(AtomicBool::new(false)),
            rename_event: None,
            follow_links,
            skip_dot_dirs,
        };
        Ok(event_loop)
    }

    // Run the event loop.
    pub fn run(self) {
        let _ = thread::Builder::new()
            .name("notify-rs inotify loop".to_string())
            .spawn(|| self.event_loop_thread());
    }

    fn event_loop_thread(mut self) {
        let mut events = mio::Events::with_capacity(16);
        loop {
            // Wait for something to happen.
            match self.poll.poll(&mut events, None) {
                Err(ref e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {
                    // System call was interrupted, we will retry
                    // TODO: Not covered by tests (to reproduce likely need to setup signal handlers)
                }
                Err(e) => panic!("poll failed: {e}"),
                Ok(()) => {}
            }

            // Process whatever happened.
            for event in &events {
                self.handle_event(event);
            }

            // Stop, if we're done.
            if !self.running {
                break;
            }
        }
    }

    // Handle a single event.
    fn handle_event(&mut self, event: &mio::event::Event) {
        match event.token() {
            MESSAGE => {
                // The channel is readable - handle messages.
                self.handle_messages()
            }
            INOTIFY => {
                // inotify has something to tell us.
                self.handle_inotify()
            }
            _ => unreachable!(),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.event_loop_rx.try_recv() {
            match msg {
                EventLoopMsg::AddWatch(path, recursive_mode, tx) => {
                    let res = self.add_watch(path, recursive_mode.is_recursive(), true);
                    self.tell_unwatched();
                    let _ = tx.send(res);
                }
                #[cfg(feature = "test-hooks")]
                EventLoopMsg::AddWatchWithHook(path, recursive_mode, mut hook, tx) => {
                    let res = self.add_watch_entries(
                        path,
                        recursive_mode.is_recursive(),
                        true,
                        |p, d| hook(p, d),
                    );
                    let _ = tx.send(res);
                }
                EventLoopMsg::RearmNonRecursive(path, tx) => {
                    let _ = tx.send(self.rearm_nonrecursive(path));
                }
                EventLoopMsg::RearmUnwatched => self.rearm_unwatched(),
                EventLoopMsg::StillWatched(path, tx) => {
                    let _ = tx.send(self.still_watched(&path));
                }
                EventLoopMsg::RemoveWatch(path, tx) => {
                    let res = self.remove_watch(path, false);
                    self.tell_unwatched();
                    let _ = tx.send(res);
                }
                EventLoopMsg::Shutdown => {
                    let _ = self.remove_all_watches();
                    if let Some(inotify) = self.inotify.take() {
                        let _ = inotify.close();
                    }
                    self.running = false;
                    break;
                }
                EventLoopMsg::Configure(config, tx) => {
                    self.configure_raw_mode(config, tx);
                }
            }
        }
    }

    fn configure_raw_mode(&mut self, _config: Config, tx: BoundSender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnected");
    }

    // meridian-rs patch: arm before deliver. Each read's events are held until
    // the directories they create are armed, so a child written into a new
    // directory after the handler sees its create raises its own event, and
    // one written before is already there for the handler to list. Upstream
    // delivers each event as it is read and arms once the queue is drained,
    // which leaves a window where a child raises nothing and is never listed.
    fn handle_inotify(&mut self) {
        let mut buffer = [0; 1024];
        // Read all buffers available.
        loop {
            let Some(inotify) = self.inotify.as_mut() else {
                break;
            };
            let mut add_watches = Vec::new();
            let mut departed = Vec::new();
            let mut deliver = Vec::new();
            match inotify.read_events(&mut buffer) {
                Ok(events) => {
                    let mut num_events = 0;
                    for event in events {
                        log::trace!("inotify event: {event:?}");

                        num_events += 1;
                        if event.mask.contains(EventMask::Q_OVERFLOW) {
                            let ev = Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan));
                            deliver.push(ev);
                            // meridian-rs patch: a lost create left its
                            // directory without a watch and without a record,
                            // so no part of the tree counts as watched until
                            // it is walked again (`rearm_unwatched`).
                            if let Some(root) = Self::watched_root(&self.watches).cloned() {
                                self.incomplete_watches.insert(root);
                                self.sync_incomplete_watch_count();
                            }
                        }

                        let path = match event.name {
                            Some(name) => self.paths.get(&event.wd).map(|root| root.join(name)),
                            None => self.paths.get(&event.wd).cloned(),
                        };

                        let path = match path {
                            Some(path) => path,
                            None => {
                                log::debug!("inotify event with unknown descriptor: {event:?}");
                                continue;
                            }
                        };

                        let mut evs = Vec::new();

                        if event.mask.contains(EventMask::MOVED_FROM) {
                            depart_by_event(&path, &event, &self.watches, &mut departed);

                            let mut moved_from = Event::new(EventKind::Modify(ModifyKind::Name(
                                RenameMode::From,
                            )))
                            .add_path(path.clone())
                            .set_tracker(event.cookie as usize);
                            // meridian-rs patch: tag directory renames so
                            // `WorkspaceFeed` invalidates departed prefixes
                            // without treating regular file renames as dirs.
                            if event.mask.contains(EventMask::ISDIR) {
                                moved_from = moved_from.set_info(INOTIFY_DIR_INFO);
                            }

                            self.rename_event = Some(moved_from.clone());

                            evs.push(moved_from);
                        } else if event.mask.contains(EventMask::MOVED_TO) {
                            let is_dir = event.mask.contains(EventMask::ISDIR);
                            let mut moved_to =
                                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                                    .set_tracker(event.cookie as usize)
                                    .add_path(path.clone());
                            // meridian-rs patch: tag directory renames.
                            if is_dir {
                                moved_to = moved_to.set_info(INOTIFY_DIR_INFO);
                            }
                            evs.push(moved_to);

                            let trackers_match =
                                self.rename_event.as_ref().and_then(|e| e.tracker())
                                    == Some(event.cookie as usize);

                            if trackers_match {
                                let rename_event = self.rename_event.take().unwrap(); // unwrap is safe because `rename_event` must be set at this point
                                evs.push(
                                    Event::new(EventKind::Modify(ModifyKind::Name(
                                        RenameMode::Both,
                                    )))
                                    .set_tracker(event.cookie as usize)
                                    .add_some_path(rename_event.paths.first().cloned())
                                    .add_path(path.clone()),
                                );
                            }
                            add_watch_by_event(
                                &path,
                                &event,
                                &self.watches,
                                &mut add_watches,
                                self.skip_dot_dirs,
                            );
                        }
                        if event.mask.contains(EventMask::MOVE_SELF) {
                            evs.push(
                                Event::new(EventKind::Modify(ModifyKind::Name(
                                    RenameMode::From,
                                )))
                                .add_path(path.clone()),
                            );
                            // TODO stat the path and get to new path
                            // - emit To and Both events
                            // - change prefix for further events
                        }
                        if event.mask.contains(EventMask::CREATE) {
                            evs.push(
                                Event::new(EventKind::Create(
                                    if event.mask.contains(EventMask::ISDIR) {
                                        CreateKind::Folder
                                    } else {
                                        CreateKind::File
                                    },
                                ))
                                .add_path(path.clone()),
                            );
                            add_watch_by_event(
                                &path,
                                &event,
                                &self.watches,
                                &mut add_watches,
                                self.skip_dot_dirs,
                            );
                        }
                        if event.mask.contains(EventMask::DELETE) {
                            evs.push(
                                Event::new(EventKind::Remove(
                                    if event.mask.contains(EventMask::ISDIR) {
                                        RemoveKind::Folder
                                    } else {
                                        RemoveKind::File
                                    },
                                ))
                                .add_path(path.clone()),
                            );
                            depart_by_event(&path, &event, &self.watches, &mut departed);
                        }
                        // meridian-rs patch: the filesystem mounted here is
                        // gone with every watch on it, and nothing else tells:
                        // the directory it covered is armed (`rewatch`).
                        if event.mask.contains(EventMask::UNMOUNT) {
                            depart_by_event(&path, &event, &self.watches, &mut departed);
                        }
                        if event.mask.contains(EventMask::DELETE_SELF) {
                            let remove_kind = match self.watches.get(&path) {
                                Some(&(_, _, _, true)) => RemoveKind::Folder,
                                Some(&(_, _, _, false)) => RemoveKind::File,
                                None => RemoveKind::Other,
                            };
                            evs.push(
                                Event::new(EventKind::Remove(remove_kind))
                                    .add_path(path.clone()),
                            );
                            depart_by_event(&path, &event, &self.watches, &mut departed);
                        }
                        if event.mask.contains(EventMask::MODIFY) {
                            evs.push(
                                Event::new(EventKind::Modify(ModifyKind::Data(
                                    DataChange::Any,
                                )))
                                .add_path(path.clone()),
                            );
                        }
                        if event.mask.contains(EventMask::CLOSE_WRITE) {
                            evs.push(
                                Event::new(EventKind::Access(AccessKind::Close(
                                    AccessMode::Write,
                                )))
                                .add_path(path.clone()),
                            );
                        }
                        if event.mask.contains(EventMask::CLOSE_NOWRITE) {
                            evs.push(
                                Event::new(EventKind::Access(AccessKind::Close(
                                    AccessMode::Read,
                                )))
                                .add_path(path.clone()),
                            );
                        }
                        if event.mask.contains(EventMask::ATTRIB) {
                            let mut ev = Event::new(EventKind::Modify(ModifyKind::Metadata(
                                MetadataKind::Any,
                            )))
                            .add_path(path.clone());
                            // meridian-rs patch: check walkability BEFORE
                            // touching `incomplete_watches` so paired parent +
                            // self `IN_ATTRIB` events on a `chmod 000/0444`
                            // lock-out never pop the marker and trigger a
                            // bogus re-arm. Once walkable again, re-arm any
                            // unwatched or incomplete subtree before delivery
                            // (skipping paths already queued in this batch by
                            // `CREATE`/`MOVED_TO` or an earlier paired event)
                            // and tag `INOTIFY_REARMED_INFO` for `feed`.
                            let is_dir = event.mask.contains(EventMask::ISDIR)
                                || (event.name.is_none()
                                    && self.watches.get(&path).is_some_and(|&(_, _, _, d)| d));
                            if is_dir
                                && !(self.skip_dot_dirs
                                    && event.name.is_some()
                                    && path.file_name().is_some_and(is_dot_name))
                            {
                                if !is_walkable_dir(&path) {
                                    self.incomplete_watches.insert(path.clone());
                                    self.sync_incomplete_watch_count();
                                } else if !add_watches.contains(&path) {
                                    let parent_recursive = path.parent().is_some_and(|p| {
                                        self.watches
                                            .get(p)
                                            .is_some_and(|&(_, _, is_rec, _)| is_rec)
                                    });
                                    let self_recursive = self
                                        .watches
                                        .get(&path)
                                        .is_some_and(|&(_, _, is_rec, _)| is_rec);
                                    if parent_recursive || self_recursive {
                                        let was_unwatched = !self.watches.contains_key(&path);
                                        let was_incomplete = self.has_incomplete_under(&path);
                                        if was_unwatched || was_incomplete {
                                            self.clear_incomplete_prefix(&path);
                                            add_watches.push(path.clone());
                                            ev = ev.set_info(INOTIFY_REARMED_INFO);
                                        }
                                    }
                                }
                            }
                            evs.push(ev);
                        }
                        if event.mask.contains(EventMask::OPEN) {
                            evs.push(
                                Event::new(EventKind::Access(AccessKind::Open(
                                    AccessMode::Any,
                                )))
                                .add_path(path.clone()),
                            );
                        }

                        deliver.extend(evs.into_iter().map(Ok));
                    }

                    // meridian-rs patch: deliver what the re-watch found
                    // BEFORE the batch's own events so a same-batch cookie
                    // sentinel cannot vouch Seen ahead of a watch-arm failure
                    // or of a directory armed again.
                    let mut found = Vec::new();
                    self.rewatch(departed, add_watches, &mut found);
                    self.tell_unwatched();
                    for ev in found.into_iter().chain(deliver) {
                        self.event_handler.handle_event(ev);
                    }

                    // All events read. Break out.
                    if num_events == 0 {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // No events read. Break out.
                    break;
                }
                Err(e) => {
                    self.event_handler.handle_event(Err(Error::io(e)));
                }
            }
        }
    }

    // meridian-rs patch: one read's re-watch, run before its events are
    // delivered (`handle_inotify`). A directory still there that could not be
    // armed whole is a capture gap, so the handler hears of it; one already
    // gone hid nothing. Upstream reports the watch limit alone.
    fn rewatch(
        &mut self,
        departed: Vec<PathBuf>,
        mut add_watches: Vec<PathBuf>,
        deliver: &mut Vec<Result<Event>>,
    ) {
        for path in departed {
            if self.rewatch_departed(&path) && !add_watches.contains(&path) {
                deliver.push(Ok(Event::new(EventKind::Modify(ModifyKind::Metadata(
                    MetadataKind::Any,
                )))
                .add_path(path.clone())
                .set_info(INOTIFY_REARMED_INFO)));
                add_watches.push(path);
            }
        }

        let mut add_iter = add_watches.into_iter();
        while let Some(path) = add_iter.next() {
            if let Err(add_watch_error) = self.add_watch(path.clone(), true, false) {
                let limit = matches!(add_watch_error.kind, ErrorKind::MaxFilesWatch);
                let exists = !is_vanished(&path);
                if limit || exists {
                    // meridian-rs patch: `add_watch_entries` already records
                    // failing child paths in `incomplete_watches`; only insert
                    // the top-level `path` here if it failed to arm itself
                    // (never poisoning an already-watched healthy parent). Also mark
                    // any unwalkable watched ancestor so restoring `+x` on a
                    // locked parent re-arms the subtree.
                    if exists && !self.watches.contains_key(&path) {
                        self.incomplete_watches.insert(path.clone());
                        self.sync_incomplete_watch_count();
                    }
                    if exists {
                        self.mark_unwalkable_ancestors(&path);
                    }
                    deliver.push(Err(add_watch_error));
                }
                // After the limit is reached every next call answers the same
                // error, so stop adding watches — record any remaining queued
                // directories as incomplete so future restores know they were
                // not armed.
                if limit {
                    for rest in add_iter {
                        if !is_vanished(&rest) {
                            self.incomplete_watches.insert(rest);
                        }
                    }
                    self.sync_incomplete_watch_count();
                    break;
                }
            }
        }
    }

    // meridian-rs patch: an event said `path` departed, and the disk can hold a
    // directory there again, armed by an earlier step: `RENAME_EXCHANGE` names
    // a path as arrived and then as departed, and an overflow loses the create
    // that followed a removal. A watch on the directory the path names now
    // stays, for no later event would bring it back. Any other goes. Returns
    // whether a directory is there without one.
    fn rewatch_departed(&mut self, path: &Path) -> bool {
        // Behind a directory that cannot be searched the disk says nothing:
        // the watch stays, and the path counts as unwatched until it is read.
        if std::fs::symlink_metadata(path).is_err() && !is_vanished(path) {
            if armed_by_parent(path, &self.watches, self.skip_dot_dirs) {
                self.incomplete_watches.insert(path.to_owned());
                self.sync_incomplete_watch_count();
            }
            return false;
        }
        let there = path.is_dir()
            && (self.follow_links || !Self::reached_through_link(&self.watches, path));
        let owned = self
            .watches
            .get(path)
            .is_some_and(|(w, ..)| self.paths.get(w).is_some_and(|owner| owner == path));
        if there && owned && self.still_watched(path).unwrap_or(false) {
            return false;
        }
        // Its one error is that no watch was held; the records are gone then too.
        let _ = self.remove_watch(path.to_owned(), true);
        there && armed_by_parent(path, &self.watches, self.skip_dot_dirs)
    }

    // meridian-rs patch: tell the handler the unwatched set when it changed
    // (`INOTIFY_UNWATCHED_INFO`). Runs once per step, after the step's arms
    // and before its events, so a path that is dropped and recorded again
    // inside one step never reads as watched.
    fn tell_unwatched(&mut self) {
        if !std::mem::take(&mut self.unwatched_changed) {
            return;
        }
        let topmost = self.unwatched_topmost();
        if topmost == self.told_unwatched {
            return;
        }
        let mut ev = Event::new(EventKind::Other).set_info(INOTIFY_UNWATCHED_INFO);
        ev.paths = topmost.clone();
        self.told_unwatched = topmost;
        self.event_handler.handle_event(Ok(ev));
    }

    fn unwatched_topmost(&self) -> Vec<PathBuf> {
        let mut topmost: Vec<PathBuf> = Vec::new();
        for path in &self.incomplete_watches {
            if !topmost.last().is_some_and(|top| path.starts_with(top)) {
                topmost.push(path.clone());
            }
        }
        topmost
    }

    // meridian-rs patch: arm each unwatched subtree again, one at a time, so
    // the rest stay recorded when the limit still refuses.
    fn rearm_unwatched(&mut self) {
        for path in self.unwatched_topmost() {
            let recursive = |p: &Path| self.watches.get(p).is_some_and(|&(_, _, rec, _)| rec);
            if !recursive(&path) && !path.parent().is_some_and(recursive) {
                continue;
            }
            if !is_vanished(&path) && !is_walkable_dir(&path) {
                continue;
            }
            self.clear_incomplete_prefix(&path);
            match self.add_watch(path, true, false) {
                Err(e) if matches!(e.kind, ErrorKind::MaxFilesWatch) => break,
                Err(e) => log::debug!("an unwatched directory stays unwatched: {e:?}"),
                Ok(()) => {}
            }
        }
        self.tell_unwatched();
    }

    fn add_watch(&mut self, path: PathBuf, is_recursive: bool, watch_self: bool) -> Result<()> {
        self.add_watch_entries(path, is_recursive, watch_self, |_, _| {})
    }

    // meridian-rs patch: walk watched ancestors of `path` and record any that
    // are currently unwalkable in `incomplete_watches` so a later `IN_ATTRIB`
    // restoring them re-arms the subtree.
    fn mark_unwalkable_ancestors(&mut self, path: &Path) {
        let mut cur = path.parent();
        while let Some(anc) = cur {
            if self.watches.contains_key(anc) {
                if !self.incomplete_watches.contains(anc) && !is_walkable_dir(anc) {
                    self.incomplete_watches.insert(anc.to_path_buf());
                    self.sync_incomplete_watch_count();
                }
            }
            cur = anc.parent();
        }
    }

    // meridian-rs patch: record a failing path in `incomplete_watches`. When a
    // nested entry (`depth > 0`) failed under an unwalkable parent, record only
    // the parent so un-stat'able regular files never leak in `incomplete_watches`.
    fn mark_incomplete(&mut self, path: &Path, depth: usize) {
        if depth > 0 {
            if let Some(parent) = path.parent() {
                if !is_walkable_dir(parent) {
                    self.incomplete_watches.insert(parent.to_path_buf());
                    self.sync_incomplete_watch_count();
                    return;
                }
            }
        }
        self.incomplete_watches.insert(path.to_path_buf());
        self.sync_incomplete_watch_count();
    }

    fn add_watch_entries<F>(
        &mut self,
        path: PathBuf,
        is_recursive: bool,
        mut watch_self: bool,
        mut before_add: F,
    ) -> Result<()>
    where
        F: FnMut(&Path, usize),
    {
        // meridian-rs patch: a directory an event named, or one above it, can
        // be a symlink by now. Its target is watched under its own path, and a
        // second arm through the link would take that watch's descriptor and
        // report its events under the link.
        let through_links = watch_self || self.follow_links || self.is_watched_root(&path);
        if !through_links && Self::reached_through_link(&self.watches, &path) {
            return Ok(());
        }
        let root_is_dir = match metadata(&path) {
            Ok(meta) => meta.is_dir(),
            Err(e) => {
                if !is_vanished(&path) {
                    self.incomplete_watches.insert(path.clone());
                    self.sync_incomplete_watch_count();
                    self.mark_unwalkable_ancestors(&path);
                }
                return Err(Error::io_watch(e));
            }
        };
        // If the watch is not recursive, or if we determine (by stat'ing the path to get its
        // metadata) that the watched path is not a directory, add a single path watch.
        if !is_recursive || !root_is_dir {
            before_add(&path, 0);
            return self.add_single_watch(path, false, true, root_is_dir);
        }

        // meridian-rs patch:
        // - consult `DirEntry::file_type().is_dir()` (Linux d_type) instead of
        //   calling `DirEntry::metadata()` (`lstat`) on every file in the tree,
        //   and pass `is_dir = true` to `add_single_watch` so it skips a second
        //   `metadata(&path)` syscall per directory;
        // - when `skip_dot_dirs` is set, prune dot-prefixed subdirectories
        //   (depth > 0 so a root under `~/.local/...` stays armed) without
        //   descending into them;
        // - skip `PathNotFound` (and `ENOTDIR`) for subdirectories (`depth > 0`)
        //   that vanished between `readdir` buffering `d_type` and
        //   `inotify_add_watch`, while still failing for the root (`depth == 0`);
        // - continue walking healthy sibling subtrees on per-subdirectory
        //   errors (`depth > 0`, other than `MaxFilesWatch`), recording only
        //   failing/unwalkable directories in `incomplete_watches` and returning
        //   the first error at the end so `rewatch` still collapses;
        // - past `MaxFilesWatch`, walk on without arming, recording the topmost
        //   directories that have no watch.
        let skip_dot_dirs = self.skip_dot_dirs;
        let mut first_err: Option<Error> = None;
        let mut limit_err: Option<Error> = None;
        let first_arm = watch_self;
        let mut walk = WalkDir::new(path)
            .follow_links(self.follow_links)
            .follow_root_links(through_links)
            .into_iter()
            .filter_entry(move |e| {
                !skip_dot_dirs
                    || e.depth() == 0
                    || !(e.file_type().is_dir() && is_dot_name(e.file_name()))
            });
        while let Some(entry_res) = walk.next() {
            let entry = match entry_res {
                Ok(e) => {
                    if !e.file_type().is_dir() {
                        continue;
                    }
                    e
                }
                Err(e) => {
                    let vanished = e.depth() > 0
                        && e.io_error().is_some_and(|io_err| {
                            io_err.kind() == std::io::ErrorKind::NotFound
                                || io_err.raw_os_error() == Some(libc::ENOTDIR)
                        });
                    if !vanished {
                        let depth = e.depth();
                        if let Some(p) = e.path() {
                            self.mark_incomplete(p, depth);
                        }
                        if first_err.is_none() {
                            let err = match e.into_io_error() {
                                Some(io_err) => Error::io(io_err),
                                None => Error::generic("walkdir failed"),
                            };
                            first_err = Some(err);
                        }
                    }
                    continue;
                }
            };
            let depth = entry.depth();
            let entry_path = entry.into_path();
            // Past the limit no new watch is admitted: record each topmost
            // directory that has none and leave its subtree unvisited. One on
            // the books is still asked for below: the kernel takes a live
            // inode again at the limit, and refuses when the path names
            // another directory than the one watched.
            if limit_err.is_some() && !self.watches.contains_key(&entry_path) {
                self.incomplete_watches.insert(entry_path);
                self.sync_incomplete_watch_count();
                walk.skip_current_dir();
                continue;
            }
            before_add(&entry_path, depth);
            match self.add_single_watch(entry_path.clone(), is_recursive, watch_self, true) {
                Ok(()) => {
                    if !is_walkable_dir(&entry_path) {
                        self.incomplete_watches.insert(entry_path);
                    } else {
                        self.incomplete_watches.remove(&entry_path);
                    }
                    self.sync_incomplete_watch_count();
                }
                Err(e)
                    if depth > 0
                        && (matches!(e.kind, ErrorKind::PathNotFound)
                            || matches!(
                                &e.kind,
                                ErrorKind::Io(io_err)
                                    if io_err.raw_os_error() == Some(libc::ENOTDIR)
                            )) =>
                {
                    continue;
                }
                Err(e) => {
                    let limit = matches!(e.kind, ErrorKind::MaxFilesWatch);
                    self.mark_incomplete(&entry_path, depth);
                    if limit {
                        // `watch()` itself fails whole; its caller holds no
                        // watcher the record could serve.
                        if first_arm {
                            return Err(e);
                        }
                        walk.skip_current_dir();
                        limit_err = Some(e);
                        continue;
                    }
                    if depth == 0 {
                        return Err(e);
                    }
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            watch_self = false;
        }

        if let Some(err) = limit_err.or(first_err) {
            return Err(err);
        }

        Ok(())
    }

    /// Idempotently ensure `path` has a live non-recursive watch without
    /// dropping queued events when `path` still refers to the same inode:
    /// call `inotify_add_watch` first (Linux returns the existing `wd` for
    /// the same inode, keeping queued events intact), and remove the previous
    /// `wd` only if the returned `wd` differs and `self.paths` still maps it
    /// to `path`.
    // meridian-rs patch: idempotent single-round-trip re-arm for
    // `.meridian/cookies` so a stale `cookie_watch_lost` never drops an
    // in-flight barrier's queued sentinel event.
    fn rearm_nonrecursive(&mut self, path: PathBuf) -> Result<()> {
        let is_dir = metadata(&path).map_err(Error::io_watch)?.is_dir();
        let old_wd = self.watches.get(&path).map(|(w, ..)| w.clone());
        let watchmask = WatchMask::ATTRIB
            | WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::CLOSE_WRITE
            | WatchMask::MODIFY
            | WatchMask::MOVED_FROM
            | WatchMask::MOVED_TO
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF;

        if let Some(ref mut inotify) = self.inotify {
            log::trace!("re-arming non-recursive inotify watch: {}", path.display());
            match inotify.watches().add(&path, watchmask) {
                Err(e) => {
                    return Err(if e.raw_os_error() == Some(libc::ENOSPC) {
                        Error::new(ErrorKind::MaxFilesWatch)
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        Error::new(ErrorKind::PathNotFound)
                    } else {
                        Error::io(e)
                    }
                    .add_path(path));
                }
                Ok(new_wd) => {
                    if let Some(old_wd) = old_wd {
                        if old_wd != new_wd && self.paths.get(&old_wd) == Some(&path) {
                            Self::remove_single_descriptor(&mut inotify.watches(), old_wd.clone());
                            self.paths.remove(&old_wd);
                        }
                    }
                    self.watches
                        .insert(path.clone(), (new_wd.clone(), watchmask, false, is_dir));
                    self.paths.insert(new_wd, path);
                    self.sync_watch_count();
                }
            }
        }
        Ok(())
    }

    // meridian-rs patch: mirror `watches.len()` into the lock-free atomic read
    // by `INotifyWatcher::watch_count`.
    #[inline]
    fn sync_watch_count(&self) {
        self.watch_count.store(self.watches.len(), Ordering::Relaxed);
    }

    // meridian-rs patch: mirror `incomplete_watches.len()` into the lock-free
    // atomic read by `INotifyWatcher::incomplete_watch_count`.
    #[inline]
    fn sync_incomplete_watch_count(&mut self) {
        self.unwatched_changed = true;
        self.incomplete_watch_count
            .store(self.incomplete_watches.len(), Ordering::Relaxed);
    }

    /// `inotify_add_watch` returns the existing `wd` exactly when `path`
    /// still names the inode that `wd` watches on this instance; any other
    /// inode gets a fresh `wd`, which is removed again at once. `MASK_ADD`
    /// with the held mask leaves a live watch unchanged. `ENOSPC` can only
    /// come from a new watch, so it too means another inode.
    // meridian-rs patch: kernel watch identity for `still_watched_timeout`.
    fn still_watched(&mut self, path: &Path) -> Result<bool> {
        let Some((old_wd, mask, ..)) = self.watches.get(path).cloned() else {
            return Ok(false);
        };
        let Some(ref mut inotify) = self.inotify else {
            return Ok(false);
        };
        match inotify.watches().add(path, mask | WatchMask::MASK_ADD) {
            Ok(new_wd) if new_wd == old_wd => Ok(true),
            Ok(new_wd) => {
                if !self.paths.contains_key(&new_wd) {
                    let _ = inotify.watches().remove(new_wd);
                }
                Ok(false)
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR)
                    || e.raw_os_error() == Some(libc::ENOSPC) =>
            {
                Ok(false)
            }
            Err(e) => Err(Error::io(e).add_path(path.to_owned())),
        }
    }

    // meridian-rs patch: the recursively watched root, the first recursive key
    // in component order: every other lies in it.
    fn watched_root(watches: &Watches) -> Option<&PathBuf> {
        watches.iter().find(|(_, w)| w.2).map(|(p, _)| p)
    }

    // meridian-rs patch: the root is its caller's to spell, a link included. A
    // walk that arms it again goes where that path leads, or it would report
    // a tree it never walked as watched.
    fn is_watched_root(&self, path: &Path) -> bool {
        Self::watched_root(&self.watches).is_some_and(|root| root == path)
    }

    // meridian-rs patch: whether a component of `path` below the watched root
    // is a symlink.
    fn reached_through_link(watches: &Watches, path: &Path) -> bool {
        let root = Self::watched_root(watches);
        path.ancestors()
            .take_while(|p| root.map_or(*p == path, |root| *p != root && p.starts_with(root)))
            .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
    }

    fn add_single_watch(
        &mut self,
        path: PathBuf,
        is_recursive: bool,
        watch_self: bool,
        is_dir: bool,
    ) -> Result<()> {
        #[cfg(feature = "test-hooks")]
        if self.fail_adds_with_max_watches.load(Ordering::Relaxed)
            // As the kernel at its limit: a live inode is taken again.
            && !self.still_watched(&path).unwrap_or(false)
        {
            return Err(Error::new(ErrorKind::MaxFilesWatch).add_path(path));
        }

        // meridian-rs patch: no WatchMask::OPEN, so a read queues no event
        // (workspace Cargo.toml, [patch.crates-io]).
        let mut watchmask = WatchMask::ATTRIB
            | WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::CLOSE_WRITE
            | WatchMask::MODIFY
            | WatchMask::MOVED_FROM
            | WatchMask::MOVED_TO;

        // meridian-rs patch: see `through_links` in `add_watch_entries`.
        if !watch_self && !self.follow_links && !self.is_watched_root(&path) {
            watchmask.insert(WatchMask::DONT_FOLLOW);
            // The inode can be watched under another path: add to that mask.
            watchmask.insert(WatchMask::MASK_ADD);
        }

        if watch_self {
            watchmask.insert(WatchMask::DELETE_SELF);
            watchmask.insert(WatchMask::MOVE_SELF);
        }

        if let Some(&(_, old_watchmask, _, _)) = self.watches.get(&path) {
            watchmask.insert(old_watchmask);
            watchmask.insert(WatchMask::MASK_ADD);
        }

        if let Some(ref mut inotify) = self.inotify {
            log::trace!("adding inotify watch: {}", path.display());

            match inotify.watches().add(&path, watchmask) {
                Err(e) => {
                    Err(if e.raw_os_error() == Some(libc::ENOSPC) {
                        // do not report inotify limits as "no more space" on linux #266
                        Error::new(ErrorKind::MaxFilesWatch)
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        Error::new(ErrorKind::PathNotFound)
                    } else {
                        Error::io(e)
                    }
                    .add_path(path))
                }
                Ok(w) => {
                    watchmask.remove(WatchMask::MASK_ADD);
                    // meridian-rs patch: two paths name one directory only
                    // through a link, unless a rename moved it. The path
                    // without a link keeps the descriptor.
                    if !watch_self
                        && !self.follow_links
                        && self.paths.get(&w).is_some_and(|owner| *owner != path)
                        && Self::reached_through_link(&self.watches, &path)
                    {
                        return Ok(());
                    }
                    // meridian-rs patch: reuse caller's `is_dir` instead of a
                    // second `metadata(&path)` syscall per directory.
                    let replaced = self
                        .watches
                        .insert(path.clone(), (w.clone(), watchmask, is_recursive, is_dir));
                    // meridian-rs patch: the path names another inode than the
                    // one watched for it. That watch would go on reporting the
                    // old directory's events under this path.
                    if let Some((old, ..)) = replaced {
                        if old != w && self.paths.get(&old) == Some(&path) {
                            Self::remove_single_descriptor(&mut inotify.watches(), old.clone());
                            self.paths.remove(&old);
                        }
                    }
                    self.paths.insert(w, path);
                    self.sync_watch_count();
                    Ok(())
                }
            }
        } else {
            Ok(())
        }
    }

    // meridian-rs patch: O(log M) check for any incomplete path at or under `path`.
    fn has_incomplete_under(&self, path: &Path) -> bool {
        self.incomplete_watches
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .next()
            .is_some_and(|p| p.starts_with(path))
    }

    // meridian-rs patch: O(log M + k) prefix removal from `incomplete_watches`.
    fn clear_incomplete_prefix(&mut self, path: &Path) {
        if self.incomplete_watches.is_empty() {
            return;
        }
        let under: Vec<PathBuf> = self
            .incomplete_watches
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|p| p.starts_with(path))
            .cloned()
            .collect();
        for p in under {
            self.incomplete_watches.remove(&p);
        }
        self.sync_incomplete_watch_count();
    }

    // meridian-rs patch: a removed directory's descendants are the range of
    // `watches` that follows it. `Path` orders component by component, so
    // every path under `path` sorts after it and before any path outside it
    // (`a/b/c` before `a/b-c`). Upstream scans every watch descriptor per
    // removed directory, which costs the whole watch set each time.
    fn remove_watch(&mut self, path: PathBuf, remove_recursive: bool) -> Result<()> {
        // meridian-rs patch: keep `incomplete_watches` consistent with removed subtrees.
        if remove_recursive {
            self.clear_incomplete_prefix(&path);
        } else {
            self.incomplete_watches.remove(&path);
            self.sync_incomplete_watch_count();
        }
        match self.watches.remove(&path) {
            None => return Err(Error::watch_not_found().add_path(path)),
            Some((w, _, is_recursive, _)) => {
                if is_recursive && !remove_recursive {
                    self.clear_incomplete_prefix(&path);
                }
                if let Some(ref mut inotify) = self.inotify {
                    let mut inotify_watches = inotify.watches();
                    log::trace!("removing inotify watch for {path:?}, remove_recursive: {remove_recursive:?}");

                    // meridian-rs patch: a descriptor another path now owns (a
                    // rename nobody was told of) stays armed for it, as below.
                    if self.paths.get(&w) == Some(&path) {
                        Self::remove_single_descriptor(&mut inotify_watches, w.clone());
                        self.paths.remove(&w);
                    }

                    if is_recursive || remove_recursive {
                        let under: Vec<PathBuf> = self
                            .watches
                            .range::<Path, _>((
                                Bound::Excluded(path.as_path()),
                                Bound::Unbounded,
                            ))
                            .map(|(p, _)| p)
                            .take_while(|p| p.starts_with(&path))
                            .cloned()
                            .collect();
                        for p in under {
                            let Some((w, ..)) = self.watches.remove(&p) else {
                                continue;
                            };
                            // A descriptor another path now owns (the same
                            // directory reached twice) stays armed for it.
                            if self.paths.get(&w) == Some(&p) {
                                Self::remove_single_descriptor(&mut inotify_watches, w.clone());
                                self.paths.remove(&w);
                            }
                        }
                    }
                }
                self.sync_watch_count();
            }
        }
        Ok(())
    }

    /// As long as we use the `inotify` crate its behaviour is specified by the documentation of
    /// a [`inotify::Watches::remove`] method:
    /// ```text
    /// Directly returns the error from the call to [inotify_rm_watch].
    /// Returns an [io::Error] with [ErrorKind]::InvalidInput,
    /// if the given WatchDescriptor did not originate from this [Inotify] instance.
    /// ```
    ///
    /// inotify documentation says, that `inotify_rm_watch` may fail with two specific errors:
    /// * EBADF - fd is not a valid file descriptor.
    /// * EINVAL - The watch descriptor wd is not valid or fd is not an inotify file descriptor.
    ///
    /// Therefore, we can ignore this errors (and log it), because
    /// * in the case, when we are removing a watch because of an caught `DELETE` or `DELETE_SELF` event we want the
    ///   path to be not watched, and in error cases it's already done (unknown file descriptor == it is not watched)
    /// * in the case, when user is trying to remove the watch, they can do nothing with that kind of an error,
    ///   it's totally internal. BUT, if there are no "strange" states (like races between user call and internal call,
    ///   when internal inotify file descriptor has already been invalidated, but the event still hasn't been handled)
    ///   they will get an [`ErrorKind::WatchNotFound`] error and can deal with it
    ///
    /// Log level is info, because it is not a "real" error. Expectedly, it may occurred only by race condition
    /// (like described above), in other cases it is a bug (but we aren't able to distinguish that states)
    fn remove_single_descriptor(watches: &mut inotify::Watches, wd: WatchDescriptor) {
        if let Err(err) = watches.remove(wd) {
            log::info!("unable to remove watch descriptor from inotify: {err:?}");
        }
    }

    fn remove_all_watches(&mut self) -> Result<()> {
        if let Some(ref mut inotify) = self.inotify {
            let mut inotify_watches = inotify.watches();
            for (w, p) in &self.paths {
                inotify_watches
                    .remove(w.clone())
                    .map_err(|e| Error::io(e).add_path(p.into()))?;
            }
            self.watches.clear();
            self.paths.clear();
            // meridian-rs patch: clear incomplete_watches alongside watches.
            self.incomplete_watches.clear();
            self.sync_watch_count();
            self.sync_incomplete_watch_count();
        }
        Ok(())
    }
}

impl INotifyWatcher {
    /// Current number of active kernel inotify watches held by this watcher.
    // meridian-rs patch: O(1) lock-free watch count for daemon status/probes.
    #[must_use]
    pub fn watch_count(&self) -> usize {
        self.watch_count.load(Ordering::Relaxed)
    }

    /// Current number of directories whose watch could not be armed or
    /// completely walked (e.g. post-start `ENOSPC` / `MaxFilesWatch` or `EACCES`).
    // meridian-rs patch: O(1) lock-free incomplete-watch count for daemon status/probes.
    #[must_use]
    pub fn incomplete_watch_count(&self) -> usize {
        self.incomplete_watch_count.load(Ordering::Relaxed)
    }

    /// Test seam: cause subsequent `add_single_watch` calls on this watcher's
    /// event loop to fail with [`ErrorKind::MaxFilesWatch`].
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn set_fail_adds_max_watches(&self, fail: bool) {
        self.fail_adds_with_max_watches
            .store(fail, Ordering::Relaxed);
    }

    /// Return a clonable handle for bounded, non-panicking non-recursive watch
    /// re-arming on this watcher's event loop.
    // meridian-rs patch: used by `WorkspaceFeed::barrier` to re-arm
    // `.meridian/cookies` within its own timeout budget.
    pub fn rearm_handle(&self) -> InotifyRearmHandle {
        InotifyRearmHandle {
            channel: self.channel.clone(),
            waker: Arc::clone(&self.waker),
        }
    }

    /// Test seam: run [`Watcher::watch`] with a callback invoked immediately
    /// before each `add_single_watch` call, receiving `(entry_path, depth)`.
    // meridian-rs patch: deterministic test hook for vanished-subdir /
    // vanished-root walk handling and bounded-IPC tests (feature-gated off in
    // release builds).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn watch_with_before_add_hook(
        &mut self,
        path: &Path,
        recursive_mode: RecursiveMode,
        hook: Box<dyn FnMut(&Path, usize) + Send>,
    ) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatchWithHook(pb, recursive_mode, hook, tx);
        self.channel.send(msg).unwrap();
        self.waker.wake().unwrap();
        rx.recv().unwrap()
    }

    fn from_event_handler(
        event_handler: Box<dyn EventHandler>,
        follow_links: bool,
        skip_dot_dirs: bool,
    ) -> Result<Self> {
        let inotify = Inotify::init()?;
        let event_loop = EventLoop::new(inotify, event_handler, follow_links, skip_dot_dirs)?;
        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        let watch_count = Arc::clone(&event_loop.watch_count);
        let incomplete_watch_count = Arc::clone(&event_loop.incomplete_watch_count);
        #[cfg(feature = "test-hooks")]
        let fail_adds_with_max_watches = Arc::clone(&event_loop.fail_adds_with_max_watches);
        event_loop.run();
        Ok(INotifyWatcher {
            channel,
            waker,
            watch_count,
            incomplete_watch_count,
            #[cfg(feature = "test-hooks")]
            fail_adds_with_max_watches,
        })
    }

    fn watch_inner(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatch(pb, recursive_mode, tx);

        // we expect the event loop to live and reply => unwraps must not panic
        self.channel.send(msg).unwrap();
        self.waker.wake().unwrap();
        rx.recv().unwrap()
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = if path.is_absolute() {
            path.to_owned()
        } else {
            let p = env::current_dir().map_err(Error::io)?;
            p.join(path)
        };
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::RemoveWatch(pb, tx);

        // we expect the event loop to live and reply => unwraps must not panic
        self.channel.send(msg).unwrap();
        self.waker.wake().unwrap();
        rx.recv().unwrap()
    }
}

impl Watcher for INotifyWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(
            Box::new(event_handler),
            config.follow_symlinks(),
            config.skip_dot_dirs(),
        )
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_inner(path, recursive_mode)
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn configure(&mut self, config: Config) -> Result<bool> {
        let (tx, rx) = bounded(1);
        self.channel.send(EventLoopMsg::Configure(config, tx))?;
        self.waker.wake()?;
        rx.recv()?
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Inotify
    }
}

impl Drop for INotifyWatcher {
    fn drop(&mut self) {
        // we expect the event loop to live => unwrap must not panic
        self.channel.send(EventLoopMsg::Shutdown).unwrap();
        self.waker.wake().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{atomic::AtomicBool, mpsc, Arc},
        thread::{self, available_parallelism},
        time::Duration,
    };

    use super::{Config, Error, ErrorKind, Event, INotifyWatcher, RecursiveMode, Result, Watcher};

    use crate::test::*;

    fn watcher() -> (TestWatcher<INotifyWatcher>, Receiver) {
        channel()
    }

    #[test]
    fn inotify_watcher_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<INotifyWatcher>();
    }

    #[test]
    fn native_error_type_on_missing_path() {
        let mut watcher = INotifyWatcher::new(|_| {}, Config::default()).unwrap();

        let result = watcher.watch(
            &PathBuf::from("/some/non/existant/path"),
            RecursiveMode::NonRecursive,
        );

        assert!(matches!(
            result,
            Err(Error {
                paths: _,
                kind: ErrorKind::PathNotFound
            })
        ))
    }

    /// Runs manually.
    ///
    /// * Save actual value of the limit: `MAX_USER_WATCHES=$(sysctl -n fs.inotify.max_user_watches)`
    /// * Run the test.
    /// * Set the limit to 0: `sudo sysctl fs.inotify.max_user_watches=0` while test is running
    /// * Wait for the test to complete
    /// * Restore the limit `sudo sysctl fs.inotify.max_user_watches=$MAX_USER_WATCHES`
    #[test]
    #[ignore = "requires changing sysctl fs.inotify.max_user_watches while test is running"]
    fn recursive_watch_calls_handler_if_creating_a_file_raises_max_files_watch() {
        use std::time::Duration;

        let tmpdir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (proc_changed_tx, proc_changed_rx) = std::sync::mpsc::channel();
        let proc_path = Path::new("/proc/sys/fs/inotify/max_user_watches");
        let mut watcher = INotifyWatcher::new(
            move |result: Result<Event>| match result {
                Ok(event) => {
                    if event.paths.first().is_some_and(|path| path == proc_path) {
                        proc_changed_tx.send(()).unwrap();
                    }
                }
                Err(e) => tx.send(e).unwrap(),
            },
            Config::default(),
        )
        .unwrap();

        watcher
            .watch(tmpdir.path(), RecursiveMode::Recursive)
            .unwrap();
        watcher
            .watch(proc_path, RecursiveMode::NonRecursive)
            .unwrap();

        // give the time to set the limit
        proc_changed_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap();

        let child_dir = tmpdir.path().join("child");
        std::fs::create_dir(child_dir).unwrap();

        let result = rx.recv_timeout(Duration::from_millis(500));

        assert!(
            matches!(
                &result,
                Ok(Error {
                    kind: ErrorKind::MaxFilesWatch,
                    paths: _,
                })
            ),
            "expected {:?}, found: {:#?}",
            ErrorKind::MaxFilesWatch,
            result
        );
    }

    /// https://github.com/notify-rs/notify/issues/678
    #[test]
    fn race_condition_on_unwatch_and_pending_events_with_deleted_descriptor() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let (tx, rx) = mpsc::channel();
        let mut inotify = INotifyWatcher::new(
            move |e: Result<Event>| {
                let e = match e {
                    Ok(e) if e.paths.is_empty() => e,
                    Ok(_) | Err(_) => return,
                };
                let _ = tx.send(e);
            },
            Config::default(),
        )
        .expect("inotify creation");

        let dir_path = tmpdir.path();
        let file_path = dir_path.join("foo");
        std::fs::File::create(&file_path).unwrap();

        let stop = Arc::new(AtomicBool::new(false));

        let handles: Vec<_> = (0..available_parallelism().unwrap().get().max(4))
            .map(|_| {
                let file_path = file_path.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::fs::File::open(&file_path).unwrap();
                    }
                })
            })
            .collect();

        let non_recursive = RecursiveMode::NonRecursive;
        for _ in 0..(handles.len() * 4) {
            inotify.watch(dir_path, non_recursive).unwrap();
            inotify.unwatch(dir_path).unwrap();
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        handles
            .into_iter()
            .for_each(|handle| handle.join().ok().unwrap_or_default());

        drop(inotify);

        let events: Vec<_> = rx.into_iter().map(|e| format!("{e:?}")).collect();

        const LOG_LEN: usize = 10;
        let events_len = events.len();
        assert!(
            events.is_empty(),
            "expected no events without path, but got {events_len}. first 10: {:#?}",
            &events[..LOG_LEN.min(events_len)]
        );
    }

    /// https://github.com/notify-rs/notify/issues/709
    #[test]
    fn remove_a_subdir_in_a_recursively_watched_parent() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let subdirectory_path_1 = tmpdir.path().join("subdir");
        let subdirectory_path_2 = subdirectory_path_1.join("nested");
        std::fs::create_dir(&subdirectory_path_1).expect("unable to create a subdir");
        std::fs::create_dir(&subdirectory_path_2).expect("unable to create a nested dir");

        let mut watcher =
            INotifyWatcher::new(|_| (), Config::default()).expect("unable to create watcher");
        watcher
            .watch(tmpdir.path(), RecursiveMode::Recursive)
            .expect("unable to watch");
        std::fs::remove_dir_all(&subdirectory_path_1).expect("unable to remove a subdir");
        let unwatch_result = watcher.unwatch(tmpdir.path());

        assert!(
            matches!(unwatch_result, Ok(())),
            "error: {unwatch_result:#?}"
        );
    }

    #[test]
    fn create_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        rx.wait_ordered_exact([
            expected(&path).create_file(),
            expected(&path).access_open_any(),
            expected(&path).access_close_write(),
        ]);
    }

    #[test]
    fn write_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&path, b"123").expect("write");

        rx.wait_ordered_exact([
            expected(&path).access_open_any(),
            expected(&path).modify_data_any().multiple(),
            expected(&path).access_close_write(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn chmod_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");
        let mut permissions = file.metadata().expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        file.set_permissions(permissions).expect("set_permissions");

        rx.wait_ordered_exact([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn rename_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_ordered_exact([
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([path, new_path]).rename_both(),
        ])
        .ensure_trackers_len(1)
        .ensure_no_tail();
    }

    #[test]
    fn delete_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_ordered_exact([expected(&file).remove_file()]);
    }

    #[test]
    fn delete_self_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&file);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_ordered_exact([
            expected(&file).modify_meta_any(),
            expected(&file).remove_file(),
        ]);
    }

    #[test]
    fn create_write_overwrite() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let overwritten_file = tmpdir.path().join("overwritten_file");
        let overwriting_file = tmpdir.path().join("overwriting_file");
        std::fs::write(&overwritten_file, "123").expect("write1");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::File::create(&overwriting_file).expect("create");
        std::fs::write(&overwriting_file, "321").expect("write2");
        std::fs::rename(&overwriting_file, &overwritten_file).expect("rename");

        rx.wait_ordered_exact([
            expected(&overwriting_file).create_file(),
            expected(&overwriting_file).access_open_any(),
            expected(&overwriting_file).access_close_write(),
            expected(&overwriting_file).access_open_any(),
            expected(&overwriting_file).modify_data_any().multiple(),
            expected(&overwriting_file).access_close_write(),
            expected(&overwriting_file).rename_from(),
            expected(&overwritten_file).rename_to(),
            expected([overwriting_file, overwritten_file]).rename_both(),
        ])
        .ensure_no_tail()
        .ensure_trackers_len(1);
    }

    #[test]
    fn create_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create");

        rx.wait_ordered_exact([expected(&path).create_folder()]);
    }

    #[test]
    fn chmod_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        std::fs::set_permissions(&path, permissions).expect("set_permissions");

        rx.wait_ordered_exact([
            expected(&path).access_open_any().optional(),
            expected(&path).modify_meta_any(),
            expected(&path).modify_meta_any(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn rename_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_ordered_exact([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([path, new_path]).rename_both(),
        ])
        .ensure_trackers_len(1);
    }

    #[test]
    fn delete_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::remove_dir(&path).expect("remove");

        rx.wait_ordered_exact([
            expected(&path).access_open_any().optional(),
            expected(&path).remove_folder(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn rename_dir_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        let new_path2 = tmpdir.path().join("new_path2");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");
        std::fs::rename(&new_path, &new_path2).expect("rename2");

        rx.wait_ordered_exact([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([&path, &new_path]).rename_both(),
            expected(&new_path).access_open_any().optional(),
            expected(&new_path).rename_from(),
            expected(&new_path2).rename_to(),
            expected([&new_path, &new_path2]).rename_both(),
        ])
        .ensure_trackers_len(2);
    }

    #[test]
    fn move_out_of_watched_dir() {
        let tmpdir = testdir();
        let subdir = tmpdir.path().join("subdir");
        let (mut watcher, mut rx) = watcher();

        let path = subdir.join("entry");
        std::fs::create_dir_all(&subdir).expect("create_dir_all");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&subdir);
        let new_path = tmpdir.path().join("entry");

        std::fs::rename(&path, &new_path).expect("rename");

        let event = rx.recv();
        let tracker = event.attrs.tracker();
        assert_eq!(event, expected(path).rename_from());
        assert!(tracker.is_some(), "tracker is none: [event:#?]");
        rx.ensure_empty();
    }

    #[test]
    fn create_write_write_rename_write_remove() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let file1 = tmpdir.path().join("entry");
        let file2 = tmpdir.path().join("entry2");
        std::fs::File::create_new(&file2).expect("create file2");
        let new_path = tmpdir.path().join("renamed");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&file1, "123").expect("write 1");
        std::fs::write(&file2, "321").expect("write 2");
        std::fs::rename(&file1, &new_path).expect("rename");
        std::fs::write(&new_path, b"1").expect("write 3");
        std::fs::remove_file(&new_path).expect("remove");

        rx.wait_ordered_exact([
            expected(&file1).create_file(),
            expected(&file1).access_open_any(),
            expected(&file1).modify_data_any().multiple(),
            expected(&file1).access_close_write(),
            expected(&file2).access_open_any(),
            expected(&file2).modify_data_any().multiple(),
            expected(&file2).access_close_write(),
            expected(&file1).access_open_any().optional(),
            expected(&file1).rename_from(),
            expected(&new_path).rename_to(),
            expected([&file1, &new_path]).rename_both(),
            expected(&new_path).access_open_any(),
            expected(&new_path).modify_data_any().multiple(),
            expected(&new_path).access_close_write(),
            expected(&new_path).remove_file(),
        ]);
    }

    #[test]
    fn rename_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path1 = tmpdir.path().join("renamed1");
        let new_path2 = tmpdir.path().join("renamed2");

        std::fs::rename(&path, &new_path1).expect("rename1");
        std::fs::rename(&new_path1, &new_path2).expect("rename2");

        rx.wait_ordered_exact([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path1).rename_to(),
            expected([&path, &new_path1]).rename_both(),
            expected(&new_path1).access_open_any().optional(),
            expected(&new_path1).rename_from(),
            expected(&new_path2).rename_to(),
            expected([&new_path1, &new_path2]).rename_both(),
        ])
        .ensure_no_tail()
        .ensure_trackers_len(2);
    }

    #[test]
    fn set_file_mtime() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);

        file.set_modified(
            std::time::SystemTime::now()
                .checked_sub(Duration::from_secs(60 * 60))
                .expect("time"),
        )
        .expect("set_time");

        assert_eq!(rx.recv(), expected(&path).modify_data_any());
        rx.ensure_empty();
    }

    #[test]
    fn write_file_non_recursive_watch() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);

        std::fs::write(&path, b"123").expect("write");

        rx.wait_ordered_exact([
            expected(&path).access_open_any(),
            expected(&path).modify_data_any().multiple(),
            expected(&path).access_close_write(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn watch_recursively_then_unwatch_child_stops_events_from_child() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        std::fs::create_dir(&subdir).expect("create");

        watcher.watch_recursively(&tmpdir);

        std::fs::File::create(&file).expect("create");

        rx.wait_ordered_exact([
            expected(&subdir).access_open_any().optional(),
            expected(&file).create_file(),
            expected(&file).access_open_any(),
            expected(&file).access_close_write(),
        ])
        .ensure_no_tail();

        watcher.watcher.unwatch(&subdir).expect("unwatch");

        std::fs::write(&file, b"123").expect("write");

        std::fs::remove_dir_all(&subdir).expect("remove_dir_all");

        rx.wait_ordered_exact([
            expected(&subdir).access_open_any().optional(),
            expected(&subdir).remove_folder(),
        ])
        .ensure_no_tail();
    }

    #[test]
    fn write_to_a_hardlink_pointed_to_the_watched_file_triggers_an_event() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        let hardlink = tmpdir.path().join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&file);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        rx.wait_ordered_exact([
            expected(&file).access_open_any(),
            expected(&file).modify_data_any().multiple(),
            expected(&file).access_close_write(),
        ]);
    }

    #[test]
    fn write_to_a_hardlink_pointed_to_the_file_in_the_watched_dir_doesnt_trigger_an_event() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        let hardlink = tmpdir.path().join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&subdir);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        let events = rx.iter().collect::<Vec<_>>();
        assert!(events.is_empty(), "unexpected events: {events:#?}");
    }

    #[test]
    #[ignore = "see https://github.com/notify-rs/notify/issues/727"]
    fn recursive_creation() {
        let tmpdir = testdir();
        let nested1 = tmpdir.path().join("1");
        let nested2 = tmpdir.path().join("1/2");
        let nested3 = tmpdir.path().join("1/2/3");
        let nested4 = tmpdir.path().join("1/2/3/4");
        let nested5 = tmpdir.path().join("1/2/3/4/5");
        let nested6 = tmpdir.path().join("1/2/3/4/5/6");
        let nested7 = tmpdir.path().join("1/2/3/4/5/6/7");
        let nested8 = tmpdir.path().join("1/2/3/4/5/6/7/8");
        let nested9 = tmpdir.path().join("1/2/3/4/5/6/7/8/9");

        let (mut watcher, mut rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::create_dir_all(&nested9).expect("create_dir_all");
        rx.wait_ordered([
            expected(&nested1).create_folder(),
            expected(&nested2).create_folder(),
            expected(&nested3).create_folder(),
            expected(&nested4).create_folder(),
            expected(&nested5).create_folder(),
            expected(&nested6).create_folder(),
            expected(&nested7).create_folder(),
            expected(&nested8).create_folder(),
            expected(&nested9).create_folder(),
        ]);
    }
}
