//! In-process kernel watcher for the move door (`docs/move.md` §8).
//!
//! Armed *off* `write.lock` before `World::settle` reads the corpus, so every
//! filesystem event landing between the start of the settle pass and the
//! cookie barrier under `write.lock` is queued ahead of the cookie in the same
//! kernel event stream. Under `write.lock`, a quiet move pays one cookie write
//! and unlink (~sub-millisecond) instead of stat'ing hundreds of thousands of
//! corpus files; a move with at most `max_drift` dirty markdown files reads
//! only those paths; any doubt (watch limit, directory event, overflow, scope
//! change, or barrier timeout) falls back to the bounded stat sweep.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher as _};

const COOKIE_DIR: &str = ".meridian/cookies";
const BARRIER_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(any(target_os = "linux", target_os = "android"))]
const ROOT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// What the move door's watcher proved under `write.lock` for the window
/// opened by [`MoveWatch::begin_window`].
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
    /// run the bounded stat-sweep fallback under `write.lock`.
    Fallback,
}

/// Window-scoped verdict accumulated since [`MoveWatch::begin_window`].
#[derive(Default, PartialEq, Eq)]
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
    /// Unrecoverable watch loss (root replaced, watch limit refused, cookie
    /// watch lost, or unwatched surviving dir): never cleared.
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
        #[cfg(any(target_os = "linux", target_os = "android"))]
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
            s.window = WindowStatus::Doubt;
            self.cookie.notify_all();
            return;
        }
        if !relevant(ev.kind) {
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if matches!(
            ev.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Both))
        ) {
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let is_dir_hint = ev.info() == Some(notify::inotify::INOTIFY_DIR_INFO);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let is_dir_hint = false;

        let is_dir_kind = is_dir_hint
            || matches!(
                ev.kind,
                EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
            );
        let is_rename = matches!(ev.kind, EventKind::Modify(ModifyKind::Name(_)));

        let mut woke_cookie = false;
        for path in &ev.paths {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            woke_cookie |= self.record_path(
                &mut s,
                path,
                rel,
                cookie_rel,
                sentinel_prefix,
                is_dir_kind,
                is_rename,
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
        path: &Path,
        rel: &Path,
        cookie_rel: &Path,
        sentinel_prefix: &str,
        is_dir_kind: bool,
        is_rename: bool,
    ) -> bool {
        if rel.as_os_str().is_empty() {
            if is_dir_kind || is_rename {
                s.window = WindowStatus::Doubt;
            }
            return false;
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
        // `.meridian-ignore` can change the hash domain scope; other
        // dot-prefixed entries (`.git`, `.meridian`, staged `.tmp` files) are
        // outside the hash domain.
        if rel == Path::new(".meridian-ignore") {
            s.window = WindowStatus::Doubt;
            return false;
        }
        if has_dot_segment(rel) {
            return false;
        }
        if rel == Path::new("meridian/domain.md") || is_dir_kind {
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
        // On Linux/Android, `INOTIFY_DIR_INFO` (`IN_ISDIR`) already marks
        // every directory event above, so any remaining non-.md/.canvas event
        // (such as an editor's `foo.tmp -> foo.md` rename) is a regular
        // non-domain file and does not taint the window. On macOS FSEvents
        // (where `is_dir_hint` is unavailable), treat non-domain renames or
        // extensionless paths conservatively as directory doubt.
        let _ = path;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        if is_rename || path.is_dir() || rel.extension().is_none() {
            s.window = WindowStatus::Doubt;
        }
        false
    }
}

pub(crate) struct MoveWatch {
    watcher: notify::RecommendedWatcher,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    cookie_armed: bool,
    sync: Arc<WatchSync>,
    root: PathBuf,
    sentinel_prefix: String,
    next_cookie: AtomicU64,
}

impl MoveWatch {
    /// Arm an in-process watcher off `write.lock` without creating any file or
    /// directory in the workspace (so an early or ambiguity refusal writes
    /// nothing). Returns `None` if the OS refuses to arm the watch, in which
    /// case the move door uses the bounded stat-sweep fallback.
    pub(crate) fn start(root: &fs::WorkspaceRoot, max_drift: usize) -> Option<Self> {
        let sync = Arc::new(WatchSync {
            state: Mutex::new(WatchState::default()),
            cookie: Condvar::new(),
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
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let cookie_armed = {
            let cookie_dir = root_path.join(COOKIE_DIR);
            if cookie_dir.is_dir() {
                watcher
                    .watch(&cookie_dir, RecursiveMode::NonRecursive)
                    .is_ok()
            } else {
                false
            }
        };
        Some(Self {
            watcher,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            cookie_armed,
            sync,
            root: root_path,
            sentinel_prefix,
            next_cookie: AtomicU64::new(0),
        })
    }

    /// Open a fresh settle window right before a full off-lock sweep runs.
    /// Permanent watch loss stays set; window-scoped dirt and transient doubt
    /// are cleared because the full sweep starting now will observe everything
    /// that landed before it.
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
    /// already present and armed and a cookie barrier sees zero changes since
    /// `begin_window`, the cold pass already reflects a quiet tree and needs
    /// no redundant second stat sweep. Never creates `.meridian/cookies`.
    pub(crate) fn is_clean_without_creating_dirs(&mut self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if !self.cookie_armed {
            return false;
        }
        if !self.root.join(COOKIE_DIR).is_dir() {
            return false;
        }
        matches!(self.barrier(false), VerifySignal::Clean)
    }

    /// Under `write.lock`, flush the kernel watcher queue with a cookie
    /// barrier (lazily creating and arming `.meridian/cookies` now that
    /// `.meridian/write.lock` already exists) and report what changed since
    /// `begin_window`.
    pub(crate) fn verify_under_lock(&mut self) -> VerifySignal {
        self.barrier(true)
    }

    fn barrier(&mut self, may_create_cookie_dir: bool) -> VerifySignal {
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
        if may_create_cookie_dir
            && !cookie_dir.is_dir()
            && std::fs::create_dir_all(&cookie_dir).is_err()
        {
            return VerifySignal::Fallback;
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            if !self.cookie_armed {
                if self
                    .watcher
                    .watch(&cookie_dir, RecursiveMode::NonRecursive)
                    .is_err()
                {
                    return VerifySignal::Fallback;
                }
                self.cookie_armed = true;
            }
            if !matches!(
                self.watcher
                    .rearm_handle()
                    .still_watched_timeout(&self.root, ROOT_PROBE_TIMEOUT),
                Ok(true)
            ) {
                let mut s = self
                    .sync
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                s.permanent_loss = true;
                return VerifySignal::Fallback;
            }
        }

        let serial = self.next_cookie.fetch_add(1, Ordering::Relaxed) + 1;
        let sentinel = cookie_dir.join(format!("{}{serial}", self.sentinel_prefix));
        if std::fs::write(&sentinel, b"1").is_err() {
            return VerifySignal::Fallback;
        }
        let _ = std::fs::remove_file(&sentinel);

        let deadline = Instant::now() + BARRIER_TIMEOUT;
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while s.seen_cookie < serial && !s.permanent_loss && s.window != WindowStatus::Doubt {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout) = self
                .sync
                .cookie
                .wait_timeout(s, remaining)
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
