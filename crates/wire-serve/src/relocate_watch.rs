//! In-process kernel watcher for the move door (`docs/move.md` §8).
//!
//! Armed *off* `write.lock` before `World::settle` reads the corpus on ordered
//! kernel event streams (Linux/Android inotify), so every filesystem event
//! landing between the start of the settle pass and the cookie barrier under
//! `write.lock` is queued ahead of the cookie in the same kernel event stream.
//! Under `write.lock`, a quiet move pays one cookie write and unlink
//! (~sub-millisecond) instead of stat'ing hundreds of thousands of corpus
//! files; a move with at most `max_drift` dirty markdown files reads only
//! those paths; any doubt (watch limit, directory event, overflow, scope
//! change, or barrier timeout) falls back to the bounded stat sweep.
//!
//! Unordered backends (such as macOS `FSEvents`, see `registry::feed::STREAM_ORDERED`)
//! return `None` from [`MoveWatch::start`] so `move.verify` uses the stat-sweep
//! fallback until an ordered watch source exists on those platforms.

use std::path::PathBuf;

/// What the move door's watcher proved under `write.lock` for the window
/// opened by [`MoveWatch::begin_window`].
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum VerifySignal {
    /// Watcher is vouched and zero domain markdown or canvas paths changed.
    Clean,
    /// Watcher is vouched and at most `max_drift` markdown paths changed (and
    /// zero canvases changed).
    DirtyMd(Vec<PathBuf>),
    /// Watcher is vouched and either a canvas changed or more than `max_drift`
    /// markdown paths changed: release `write.lock` immediately and replan off
    /// the lock without running a stat sweep.
    Replan,
    /// Watcher cannot vouch the window (failed to arm, permanent watch loss,
    /// directory change, domain-config change, overflow, or cookie timeout):
    /// run the stat-sweep fallback under `write.lock`.
    Fallback,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) struct MoveWatch;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl MoveWatch {
    pub(crate) fn start(_root: &fs::WorkspaceRoot, _max_drift: usize) -> Option<Self> {
        None
    }

    pub(crate) fn begin_window(&self) {}

    pub(crate) fn is_clean_without_creating_dirs(&mut self) -> bool {
        false
    }

    pub(crate) fn verify_under_lock(&mut self) -> VerifySignal {
        VerifySignal::Fallback
    }
}

#[cfg(all(test, not(any(target_os = "linux", target_os = "android"))))]
mod unordered_tests {
    use super::*;

    #[test]
    fn move_watch_does_not_arm_on_unordered_platforms() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(tmp.path().to_path_buf());
        assert!(MoveWatch::start(&root, 64).is_none());
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod ordered {
    use std::collections::BTreeSet;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
    use notify::{EventKind, RecursiveMode, Watcher as _};

    use super::VerifySignal;

    const COOKIE_DIR: &str = ".meridian/cookies";
    const BARRIER_TIMEOUT: Duration = Duration::from_millis(250);

    /// Window-scoped verdict accumulated since [`MoveWatch::begin_window`].
    #[derive(Debug, Default, PartialEq, Eq)]
    enum WindowStatus {
        /// Only bounded `.md` paths (possibly zero) have been seen.
        #[default]
        Tracked,
        /// Either a `.canvas` changed or more than `max_drift` `.md` paths changed.
        Replan,
        /// Directory change, domain-config edit, overflow, or watcher error.
        Doubt,
    }

    #[derive(Default)]
    struct WatchState {
        /// Unrecoverable watch loss (root replaced, watch limit refused, or
        /// unwatched surviving dir): never cleared.
        permanent_loss: bool,
        /// Window-scoped status: cleared by `begin_window` right before a full
        /// off-lock sweep re-baselines the corpus.
        window: WindowStatus,
        /// Distinct workspace-relative `.md` paths touched in this window.
        dirty_md: BTreeSet<PathBuf>,
        /// Highest cookie serial sighted on the watcher callback thread.
        seen_cookie: u64,
    }

    struct WatchSync {
        state: Mutex<WatchState>,
        cookie: Condvar,
        /// Flipped `true` when the watcher sees [`COOKIE_DIR`] (or `.meridian`)
        /// removed/moved or when the kernel queue overflows, so the next
        /// barrier re-arms even if the filesystem reuses `(st_dev, st_ino)`.
        cookie_watch_lost: AtomicBool,
        max_drift: usize,
    }

    impl WatchSync {
        fn handle_event(
            &self,
            root: &Path,
            cookie_rel: &Path,
            sentinel_prefix: &str,
            event: notify::Result<notify::Event>,
        ) {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Ok(ev) = &event
                && ev.info() == Some(notify::inotify::INOTIFY_UNWATCHED_INFO)
            {
                s.permanent_loss = true;
                self.cookie.notify_all();
                return;
            }
            let ev = match event {
                Ok(ev) => ev,
                Err(err) => {
                    if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) {
                        s.permanent_loss = true;
                    } else {
                        s.window = WindowStatus::Doubt;
                    }
                    self.cookie.notify_all();
                    return;
                }
            };
            if ev.need_rescan() {
                self.cookie_watch_lost.store(true, Ordering::Release);
                s.window = WindowStatus::Doubt;
                self.cookie.notify_all();
                return;
            }
            if ev.info() == Some(notify::inotify::INOTIFY_REARMED_INFO) {
                s.window = WindowStatus::Doubt;
                self.cookie.notify_all();
                return;
            }
            if !relevant(ev.kind) {
                return;
            }
            if matches!(
                ev.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both))
            ) {
                return;
            }
            let is_dir_hint = ev.info() == Some(notify::inotify::INOTIFY_DIR_INFO);
            let is_dir_kind = is_dir_hint
                || matches!(
                    ev.kind,
                    EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
                );
            let is_rename = matches!(ev.kind, EventKind::Modify(ModifyKind::Name(_)));
            let is_remove_or_rename = is_rename || matches!(ev.kind, EventKind::Remove(_));

            let mut woke_cookie = false;
            for path in &ev.paths {
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                woke_cookie |= self.record_path(
                    &mut s,
                    rel,
                    cookie_rel,
                    sentinel_prefix,
                    is_dir_kind,
                    is_rename,
                    is_remove_or_rename,
                );
            }
            if woke_cookie || s.permanent_loss || s.window == WindowStatus::Doubt {
                self.cookie.notify_all();
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn record_path(
            &self,
            s: &mut WatchState,
            rel: &Path,
            cookie_rel: &Path,
            sentinel_prefix: &str,
            is_dir_kind: bool,
            is_rename: bool,
            is_remove_or_rename: bool,
        ) -> bool {
            if rel.as_os_str().is_empty() {
                if is_dir_kind || is_rename {
                    s.window = WindowStatus::Doubt;
                }
                return false;
            }
            // Deletion or rename of `.meridian/cookies` (or `.meridian`)
            // drops the direct cookie watch; force re-arm on the next barrier.
            if is_remove_or_rename && (rel == cookie_rel || cookie_rel.starts_with(rel)) {
                self.cookie_watch_lost.store(true, Ordering::Release);
            }
            // Cookie sighting upstream of the dot-segment filter.
            if let Ok(under_cookies) = rel.strip_prefix(cookie_rel) {
                if let Some(name) = under_cookies.file_name().and_then(|n| n.to_str())
                    && let Some(serial_str) = name.strip_prefix(sentinel_prefix)
                    && let Ok(serial) = serial_str.parse::<u64>()
                    && serial > s.seen_cookie
                {
                    s.seen_cookie = serial;
                    return true;
                }
                return false;
            }
            // Dot-prefixed entries (`.git`, `.meridian`, staged `.tmp` files)
            // are outside the hash domain.
            if has_dot_segment(rel) {
                return false;
            }
            if rel == Path::new(fs::domain::DOMAIN_CONFIG_PATH)
                || rel == Path::new(fs::domain::CONFIG_FILE_NAME)
                || is_dir_kind
            {
                s.window = WindowStatus::Doubt;
                return false;
            }
            if is_md_path(rel) {
                if s.window == WindowStatus::Tracked {
                    s.dirty_md.insert(rel.to_path_buf());
                    if s.dirty_md.len() > self.max_drift {
                        s.window = WindowStatus::Replan;
                        s.dirty_md.clear();
                    }
                }
                return false;
            }
            if is_canvas_path(rel) {
                if s.window == WindowStatus::Tracked {
                    s.window = WindowStatus::Replan;
                }
                return false;
            }
            false
        }
    }

    pub(crate) struct MoveWatch {
        watcher: notify::RecommendedWatcher,
        cookie_armed: Option<(u64, u64)>,
        sync: Arc<WatchSync>,
        root: PathBuf,
        sentinel_prefix: String,
        next_cookie: AtomicU64,
    }

    impl MoveWatch {
        /// Arm an in-process watcher off `write.lock` without creating any
        /// file or directory in the workspace (so an early or ambiguity
        /// refusal writes nothing). Returns `None` if the stream is unordered
        /// or the OS refuses to arm the watch, in which case the move door
        /// uses the stat-sweep fallback.
        pub(crate) fn start(root: &fs::WorkspaceRoot, max_drift: usize) -> Option<Self> {
            Self::start_if_ordered(root, max_drift, true)
        }

        fn start_if_ordered(
            root: &fs::WorkspaceRoot,
            max_drift: usize,
            stream_ordered: bool,
        ) -> Option<Self> {
            if !stream_ordered {
                return None;
            }
            let sync = Arc::new(WatchSync {
                state: Mutex::new(WatchState::default()),
                cookie: Condvar::new(),
                cookie_watch_lost: AtomicBool::new(false),
                max_drift,
            });
            let sink = Arc::clone(&sync);
            let root_path = root.0.canonicalize().unwrap_or_else(|_| root.0.clone());
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let sentinel_prefix = format!("move-{}-{nanos}-", std::process::id());
            let cb_prefix = sentinel_prefix.clone();
            let cb_root = root_path.clone();
            let cookie_rel = PathBuf::from(COOKIE_DIR);
            let mut watcher = notify::RecommendedWatcher::new(
                move |event: notify::Result<notify::Event>| {
                    sink.handle_event(&cb_root, &cookie_rel, &cb_prefix, event);
                },
                notify::Config::default()
                    .with_follow_symlinks(false)
                    .with_skip_dot_dirs(true),
            )
            .ok()?;
            if watcher.watch(&root_path, RecursiveMode::Recursive).is_err() {
                return None;
            }
            let cookie_dir = root_path.join(COOKIE_DIR);
            let cookie_armed = if cookie_dir.is_dir()
                && watcher
                    .watch(&cookie_dir, RecursiveMode::NonRecursive)
                    .is_ok()
            {
                dir_identity(&cookie_dir).ok()
            } else {
                None
            };
            Some(Self {
                watcher,
                cookie_armed,
                sync,
                root: root_path,
                sentinel_prefix,
                next_cookie: AtomicU64::new(0),
            })
        }

        /// Open a fresh settle window right before a full off-lock sweep runs.
        /// Permanent watch loss stays set; window-scoped dirt and transient
        /// doubt are cleared because the full sweep starting now will observe
        /// everything that landed before it.
        pub(crate) fn begin_window(&self) {
            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            s.window = WindowStatus::Tracked;
            s.dirty_md.clear();
        }

        /// Fast off-lock check after a cold pass: if the cookie directory is
        /// already present and armed on the same inode and a cookie barrier
        /// sees zero changes since `begin_window`, the cold pass already
        /// reflects a quiet tree and needs no redundant second stat sweep.
        /// Never creates `.meridian/cookies`.
        pub(crate) fn is_clean_without_creating_dirs(&mut self) -> bool {
            let Some(armed_id) = self.cookie_armed else {
                return false;
            };
            if self.sync.cookie_watch_lost.load(Ordering::Acquire) {
                return false;
            }
            let cookie_dir = self.root.join(COOKIE_DIR);
            if dir_identity(&cookie_dir).ok() != Some(armed_id) {
                return false;
            }
            matches!(self.barrier(false), VerifySignal::Clean)
        }

        /// Under `write.lock`, flush the kernel watcher queue with a cookie
        /// barrier (lazily creating and arming `.meridian/cookies` now that
        /// `.meridian/write.lock` already exists) and report what changed
        /// since `begin_window`. All watcher IPC and waiting share one
        /// `BARRIER_TIMEOUT` deadline.
        pub(crate) fn verify_under_lock(&mut self) -> VerifySignal {
            self.barrier(true)
        }

        fn barrier(&mut self, may_create_cookie_dir: bool) -> VerifySignal {
            self.barrier_with_timeout(may_create_cookie_dir, BARRIER_TIMEOUT)
        }

        fn ensure_watches_within_deadline(
            &mut self,
            cookie_dir: &Path,
            created: bool,
            id: (u64, u64),
            deadline: Instant,
        ) -> bool {
            let remaining = || {
                deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
            };
            let Some(left) = remaining() else {
                return false;
            };
            let handle = self.watcher.rearm_handle();
            match handle.still_watched_timeout(&self.root, left) {
                Ok(true) => {}
                Ok(false) => {
                    let mut s = self
                        .sync
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    s.permanent_loss = true;
                    return false;
                }
                Err(_) => return false,
            }

            let lost = self.sync.cookie_watch_lost.swap(false, Ordering::AcqRel);
            if created || lost || self.cookie_armed != Some(id) {
                let Some(left) = remaining() else {
                    if lost {
                        self.sync.cookie_watch_lost.store(true, Ordering::Release);
                    }
                    return false;
                };
                if handle.rearm_nonrecursive_timeout(cookie_dir, left).is_err() {
                    self.cookie_armed = None;
                    if lost {
                        self.sync.cookie_watch_lost.store(true, Ordering::Release);
                    }
                    return false;
                }
                self.cookie_armed = Some(id);
            }
            true
        }

        fn barrier_with_timeout(
            &mut self,
            may_create_cookie_dir: bool,
            timeout: Duration,
        ) -> VerifySignal {
            let deadline = Instant::now() + timeout;
            {
                let s = self
                    .sync
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if s.permanent_loss || s.window == WindowStatus::Doubt {
                    return VerifySignal::Fallback;
                }
            }

            let cookie_dir = self.root.join(COOKIE_DIR);
            let mut created = false;
            if !cookie_dir.is_dir() {
                if !may_create_cookie_dir || std::fs::create_dir_all(&cookie_dir).is_err() {
                    return VerifySignal::Fallback;
                }
                created = true;
            }
            let Ok(id) = dir_identity(&cookie_dir) else {
                return VerifySignal::Fallback;
            };
            if !self.ensure_watches_within_deadline(&cookie_dir, created, id, deadline) {
                return VerifySignal::Fallback;
            }

            let serial = self.next_cookie.fetch_add(1, Ordering::Relaxed) + 1;
            let sentinel = cookie_dir.join(format!("{}{serial}", self.sentinel_prefix));
            if std::fs::write(&sentinel, b"1").is_err() {
                let _ = std::fs::remove_file(&sentinel);
                return VerifySignal::Fallback;
            }
            let _ = std::fs::remove_file(&sentinel);

            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while s.seen_cookie < serial && !s.permanent_loss && s.window != WindowStatus::Doubt {
                let Some(left) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    break;
                };
                let (guard, timeout) = self
                    .sync
                    .cookie
                    .wait_timeout(s, left)
                    .unwrap_or_else(PoisonError::into_inner);
                s = guard;
                if timeout.timed_out() {
                    break;
                }
            }

            if s.permanent_loss || s.window == WindowStatus::Doubt || s.seen_cookie < serial {
                return VerifySignal::Fallback;
            }
            if s.window == WindowStatus::Replan {
                return VerifySignal::Replan;
            }
            if s.dirty_md.is_empty() {
                VerifySignal::Clean
            } else {
                VerifySignal::DirtyMd(s.dirty_md.iter().cloned().collect())
            }
        }
    }

    fn dir_identity(dir: &Path) -> std::io::Result<(u64, u64)> {
        let meta = std::fs::metadata(dir)?;
        Ok((meta.dev(), meta.ino()))
    }

    fn relevant(kind: EventKind) -> bool {
        match kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
            EventKind::Access(_) => false,
            _ => true,
        }
    }

    fn has_dot_segment(rel: &Path) -> bool {
        rel.components()
            .any(|c| c.as_os_str().to_str().is_some_and(|s| s.starts_with('.')))
    }

    fn is_md_path(rel: &Path) -> bool {
        rel.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
    }

    fn is_canvas_path(rel: &Path) -> bool {
        rel.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("canvas"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use notify::event::MetadataKind;

        fn make_sync() -> WatchSync {
            WatchSync {
                state: Mutex::new(WatchState::default()),
                cookie: Condvar::new(),
                cookie_watch_lost: AtomicBool::new(false),
                max_drift: 64,
            }
        }

        #[test]
        fn inotify_rearmed_info_marks_window_doubt() {
            let sync = make_sync();
            let root = PathBuf::from("/tmp/ws");
            let cookie_rel = PathBuf::from(COOKIE_DIR);
            let ev = notify::Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)))
                .add_path(root.join("sub"))
                .set_info(notify::inotify::INOTIFY_REARMED_INFO);
            sync.handle_event(&root, &cookie_rel, "move-1-", Ok(ev));
            assert_eq!(sync.state.lock().unwrap().window, WindowStatus::Doubt);
        }

        #[test]
        fn domain_config_files_mark_window_doubt() {
            let root = PathBuf::from("/tmp/ws");
            let cookie_rel = PathBuf::from(COOKIE_DIR);
            for cfg_path in [fs::domain::DOMAIN_CONFIG_PATH, fs::domain::CONFIG_FILE_NAME] {
                let sync = make_sync();
                let ev = notify::Event::new(EventKind::Modify(ModifyKind::Any))
                    .add_path(root.join(cfg_path));
                sync.handle_event(&root, &cookie_rel, "move-1-", Ok(ev));
                assert_eq!(
                    sync.state.lock().unwrap().window,
                    WindowStatus::Doubt,
                    "expected Doubt for {cfg_path}"
                );
            }
        }

        #[test]
        fn cookie_dir_deleted_and_replaced_rearms_cleanly() {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(tmp.path().to_path_buf());
            let cookie_dir = root.0.join(COOKIE_DIR);
            std::fs::create_dir_all(&cookie_dir).unwrap();

            let mut watch = MoveWatch::start(&root, 64).expect("watch should arm on Linux");
            assert!(matches!(watch.verify_under_lock(), VerifySignal::Clean));

            // Remove `.meridian/cookies` completely and verify the next
            // barrier re-creates, re-arms, and returns Clean promptly.
            std::fs::remove_dir_all(&cookie_dir).unwrap();
            let start = Instant::now();
            assert!(matches!(watch.verify_under_lock(), VerifySignal::Clean));
            assert!(
                start.elapsed() < BARRIER_TIMEOUT,
                "re-arming deleted cookie dir should not stall for BARRIER_TIMEOUT"
            );

            // Replace `.meridian/cookies` with a fresh directory (new inode)
            // and verify the next barrier detects the identity change and
            // re-arms cleanly without stalling.
            let moved = root.0.join(".meridian/cookies.old");
            std::fs::rename(&cookie_dir, &moved).unwrap();
            std::fs::create_dir_all(&cookie_dir).unwrap();
            let start = Instant::now();
            assert!(matches!(watch.verify_under_lock(), VerifySignal::Clean));
            assert!(
                start.elapsed() < BARRIER_TIMEOUT,
                "re-arming replaced cookie dir should not stall for BARRIER_TIMEOUT"
            );
        }

        #[test]
        fn unordered_stream_refuses_to_arm_move_watch() {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(tmp.path().to_path_buf());
            assert!(MoveWatch::start_if_ordered(&root, 64, false).is_none());
        }

        #[test]
        fn barrier_respects_single_shared_deadline_before_rearm() {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(tmp.path().to_path_buf());
            let mut watch = MoveWatch::start(&root, 64).expect("watch should arm on Linux");
            assert!(watch.cookie_armed.is_none());
            // With an exhausted deadline, barrier must bail immediately before
            // invoking root-probe or cookie-rearm IPC and leave cookie_armed
            // unset.
            let start = Instant::now();
            assert!(matches!(
                watch.barrier_with_timeout(true, Duration::ZERO),
                VerifySignal::Fallback
            ));
            assert!(start.elapsed() < Duration::from_millis(50));
            assert!(watch.cookie_armed.is_none());
            // With the normal BARRIER_TIMEOUT, the same watcher lazily arms
            // `.meridian/cookies` via `rearm_nonrecursive_timeout` and returns
            // Clean.
            assert!(matches!(watch.verify_under_lock(), VerifySignal::Clean));
            assert!(watch.cookie_armed.is_some());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use ordered::MoveWatch;
