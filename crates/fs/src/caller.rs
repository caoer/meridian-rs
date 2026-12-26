//! Does anyone still wait for the work on this thread?
//!
//! A host that serves a request [`watch`]es its caller for as long as the
//! request is in dispatch. The waits and scans below it — the memo
//! ([`crate::lock_memo_for_caller`]), a flight another call leads
//! ([`wait_while`]), the domain walk, the stat pass, the mover reads — ask
//! [`check`] as they go, and once nobody waits they end with an error their
//! caller already handles. A thread nobody watches is never told to stop: the
//! CLI, a background rebuild, a push loop.
//!
//! **What is never dropped.** The first byte that moves in the workspace
//! ([`landed`], called by the one rename and the one unlink of this crate and
//! by the run plane before it spawns a child) ends the watch until the
//! request's next part ([`next_part`]), so a batch that began is finished with
//! its receipt and its frame. [`hold`] ends it for a scope whose result is
//! everyone's, and [`while_wanted`] for as long as another caller waits on the
//! same work.
//!
//! The rules a request is dropped by: `docs/wire-contract.md` §8.1.1.

use std::cell::RefCell;
use std::io;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often a watched thread looks at its caller. A look is one system call,
/// so a scan that asks per file must not pay it per file.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// Why nobody waits for the work any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// The caller closed its connection.
    Left,
    /// The process is stopping and will answer nobody.
    Stopping,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Gone::Left => "its caller closed the connection",
            Gone::Stopping => "the engine is stopping",
        })
    }
}

impl std::error::Error for Gone {}

type Look = Box<dyn Fn() -> Option<Gone> + Send + Sync>;
type Wanted = Arc<dyn Fn() -> bool + Send + Sync>;

/// One caller under watch, shared with the workers of a parallel scan.
struct Watched {
    look: Look,
    look_every: Duration,
    since: Instant,
    /// Microseconds after `since` before which nobody looks again.
    next_look: AtomicU64,
    /// The gravest answer so far: a caller that left stays gone, and a stop
    /// after it still counts.
    gone: AtomicU8,
    /// Some check ended work because of it.
    dropped: AtomicBool,
}

impl Watched {
    fn gone(&self) -> Option<Gone> {
        let already = self.gone.load(Ordering::Relaxed);
        if already < 2 {
            let check_now = if self.look_every.is_zero() {
                true
            } else {
                let now = u64::try_from(self.since.elapsed().as_micros()).unwrap_or(u64::MAX);
                if now >= self.next_look.load(Ordering::Relaxed) {
                    let every = u64::try_from(self.look_every.as_micros()).unwrap_or(u64::MAX);
                    self.next_look
                        .store(now.saturating_add(every), Ordering::Relaxed);
                    true
                } else {
                    false
                }
            };
            if check_now {
                let seen = match (self.look)() {
                    None => 0,
                    Some(Gone::Left) => 1,
                    Some(Gone::Stopping) => 2,
                };
                self.gone.fetch_max(seen, Ordering::Relaxed);
            }
        }
        match self.gone.load(Ordering::Relaxed) {
            0 => None,
            1 => Some(Gone::Left),
            _ => Some(Gone::Stopping),
        }
    }
}

struct State {
    watched: Arc<Watched>,
    landed: bool,
    holds: usize,
    wanted: Vec<Wanted>,
}

thread_local! {
    static CALLER: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    CALLER
        .try_with(|cell| cell.borrow_mut().as_mut().map(f))
        .ok()
        .flatten()
}

/// The watch over one request's caller; the thread is unwatched again when it
/// drops. Not `Send`: it describes the thread that opened it.
#[must_use = "the watch ends when this guard drops"]
pub struct Watch {
    /// `false` for a watch opened inside another: the outer one governs.
    owner: bool,
    _thread_bound: PhantomData<*const ()>,
}

/// Watch the caller of the request this thread is about to serve. `look`
/// answers `Some` once nobody waits for it; it is asked at most every 50 ms,
/// from this thread and from the workers of its scans.
pub fn watch(look: impl Fn() -> Option<Gone> + Send + Sync + 'static) -> Watch {
    watch_with_cadence(LOOK_EVERY, look)
}

/// Watch a cheap in-process cancellation flag (e.g. an atomic stop/cancel
/// boolean): `look` is asked immediately on every [`check`] with no 50 ms
/// blind window, while condvar waits ([`wait_while`], [`wait_timeout_while`])
/// still poll at [`LOOK_EVERY`].
pub fn watch_flag(look: impl Fn() -> Option<Gone> + Send + Sync + 'static) -> Watch {
    watch_with_cadence(Duration::ZERO, look)
}

/// Test helper: like [`watch`] with an explicit poll cadence.
#[doc(hidden)]
pub fn watch_every(
    look_every: Duration,
    look: impl Fn() -> Option<Gone> + Send + Sync + 'static,
) -> Watch {
    watch_with_cadence(look_every, look)
}

fn watch_with_cadence(
    look_every: Duration,
    look: impl Fn() -> Option<Gone> + Send + Sync + 'static,
) -> Watch {
    let owner = CALLER
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_some() {
                return false;
            }
            let watched = Arc::new(Watched {
                look: Box::new(look),
                look_every,
                since: Instant::now(),
                next_look: AtomicU64::new(0),
                gone: AtomicU8::new(0),
                dropped: AtomicBool::new(false),
            });
            *slot = Some(State {
                watched,
                landed: false,
                holds: 0,
                wanted: Vec::new(),
            });
            true
        })
        .unwrap_or(false);
    Watch {
        owner,
        _thread_bound: PhantomData,
    }
}

/// Why this thread's work was ended, `None` when it was not — or when what
/// was ended was only a part and the request went on to land something.
#[must_use]
pub fn dropped() -> Option<Gone> {
    with(|state| {
        (!state.landed && state.watched.dropped.load(Ordering::Relaxed))
            .then(|| state.watched.gone())
            .flatten()
    })
    .flatten()
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.owner {
            let _ = CALLER.try_with(|cell| cell.borrow_mut().take());
        }
    }
}

/// What a scan's worker threads ask in the place of the thread that waits for
/// them. Inert when that thread is unwatched, or past the point of dropping.
#[derive(Clone, Default)]
pub struct Asker {
    watched: Option<Arc<Watched>>,
    wanted: Vec<Wanted>,
}

impl Asker {
    /// [`check`], asked from any thread.
    ///
    /// # Errors
    /// The error of [`check`].
    pub fn check(&self) -> io::Result<()> {
        let Some(watched) = &self.watched else {
            return Ok(());
        };
        let Some(gone) = watched.gone() else {
            return Ok(());
        };
        // A stopping process answers the others no more than this caller.
        if gone == Gone::Left && self.wanted.iter().any(|wanted| wanted()) {
            return Ok(());
        }
        watched.dropped.store(true, Ordering::Relaxed);
        Err(io::Error::new(io::ErrorKind::ConnectionAborted, gone))
    }
}

/// This thread's question, for its scan's workers.
#[must_use]
pub fn asker() -> Asker {
    with(|state| {
        if state.landed || state.holds > 0 {
            return Asker::default();
        }
        Asker {
            watched: Some(Arc::clone(&state.watched)),
            wanted: state.wanted.clone(),
        }
    })
    .unwrap_or_default()
}

/// `Ok` while someone waits for this thread's work, or while dropping it is
/// not allowed (the module docs name the three cases).
///
/// # Errors
/// [`io::ErrorKind::ConnectionAborted`] carrying a [`Gone`]. No other kind
/// fits: `Interrupted` is retried by `std`'s readers, and `WouldBlock` is this
/// engine's "busy, try again".
pub fn check() -> io::Result<()> {
    asker().check()
}

/// A byte is about to move in the workspace, or a child to start: from here to
/// the request's next part the work is finished, whoever still waits for it.
/// Marks the calling thread: when a helper thread starts the child, the thread
/// that opened the watch says it again before its own next wait.
pub fn landed() {
    with(|state| state.landed = true);
}

/// The request's next independent part starts here: what the part before it
/// landed is whole, so the caller counts again.
///
/// # Errors
/// The error of [`check`]: the part must not start.
pub fn next_part() -> io::Result<()> {
    with(|state| state.landed = false);
    check()
}

/// While this lives, the thread's work is finished whoever waits for it.
#[must_use = "the hold ends when this guard drops"]
pub struct Hold(PhantomData<*const ()>);

/// Finish what this scope does: its result serves every caller, or the code in
/// it has no way to say it stopped.
pub fn hold() -> Hold {
    with(|state| state.holds += 1);
    Hold(PhantomData)
}

impl Drop for Hold {
    fn drop(&mut self) {
        with(|state| state.holds = state.holds.saturating_sub(1));
    }
}

/// While this lives, the work outlives its own caller as long as another one
/// wants it.
#[must_use = "the wish ends when this guard drops"]
pub struct WhileWanted(PhantomData<*const ()>);

/// Finish what this scope does while `wanted` answers true, even once the
/// caller left. A stopping process still ends it.
pub fn while_wanted(wanted: impl Fn() -> bool + Send + Sync + 'static) -> WhileWanted {
    with(|state| state.wanted.push(Arc::new(wanted)));
    WhileWanted(PhantomData)
}

impl Drop for WhileWanted {
    fn drop(&mut self) {
        with(|state| state.wanted.pop());
    }
}

/// Is anyone's caller under watch on this thread?
pub(crate) fn watched() -> bool {
    with(|_| ()).is_some()
}

/// Poll cadence while this thread's watch is active and not held/landed.
fn watch_poll_interval() -> Option<Duration> {
    with(|state| {
        (!state.landed && state.holds == 0).then(|| {
            if state.watched.look_every.is_zero() {
                LOOK_EVERY
            } else {
                state.watched.look_every
            }
        })
    })
    .flatten()
}

/// [`Condvar::wait_while`] that also ends once nobody waits for this thread's
/// work. The guard comes back either way, for the bookkeeping of a waiter that
/// leaves; `condition` may still hold when the second value is an error.
pub fn wait_while<'a, T>(
    signal: &Condvar,
    mut guard: MutexGuard<'a, T>,
    mut condition: impl FnMut(&mut T) -> bool,
) -> (MutexGuard<'a, T>, io::Result<()>) {
    let Some(step) = watch_poll_interval() else {
        return (
            signal
                .wait_while(guard, condition)
                .unwrap_or_else(PoisonError::into_inner),
            Ok(()),
        );
    };
    while condition(&mut guard) {
        if let Err(gone) = check() {
            return (guard, Err(gone));
        }
        guard = signal
            .wait_timeout(guard, step)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    (guard, Ok(()))
}

/// Bounded [`wait_while`]: waits until `condition` becomes `false`, `deadline`
/// elapses, or nobody waits for this thread's work any more.
///
/// Returns `Ok(true)` when `condition` became `false`, `Ok(false)` when
/// `deadline` elapsed with `condition` still `true`, and `Err(gone)` when
/// [`check`] ended the wait early.
pub fn wait_timeout_while<'a, T>(
    signal: &Condvar,
    mut guard: MutexGuard<'a, T>,
    deadline: Instant,
    mut condition: impl FnMut(&mut T) -> bool,
) -> (MutexGuard<'a, T>, io::Result<bool>) {
    let step = watch_poll_interval();
    while condition(&mut guard) {
        if step.is_some()
            && let Err(gone) = check()
        {
            return (guard, Err(gone));
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return (guard, Ok(false));
        };
        let wait = step.map_or(left, |s| left.min(s));
        guard = signal
            .wait_timeout(guard, wait)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    (guard, Ok(true))
}

#[cfg(test)]
mod tests {
    use super::{
        Gone, asker, check, dropped, hold, landed, next_part, wait_while, watch, while_wanted,
    };
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn an_unwatched_thread_is_never_told_to_stop() {
        assert!(check().is_ok());
        assert!(next_part().is_ok());
        assert!(asker().check().is_ok());
    }

    #[test]
    fn a_caller_that_left_ends_the_work_until_a_byte_lands_and_again_at_the_next_part() {
        let watch = watch(|| Some(Gone::Left));
        assert_eq!(dropped(), None, "nothing has asked yet");
        let refused = check().unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(dropped(), Some(Gone::Left));
        landed();
        assert_eq!(dropped(), None, "the request went on");
        assert!(check().is_ok(), "a batch that began is finished");
        assert!(asker().check().is_ok(), "by its workers too");
        assert!(next_part().is_err(), "the next part does not start");
        drop(watch);
        assert!(check().is_ok(), "the watch ends with its guard");
    }

    #[test]
    fn a_hold_outranks_a_stop_and_a_wish_only_a_caller_that_left() {
        let stopping = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&stopping);
        let first = watch(|| Some(Gone::Left));
        {
            let _wanted = while_wanted(|| true);
            assert!(check().is_ok(), "another caller waits on it");
        }
        assert!(check().is_err());
        drop(first);

        let _watch = watch(move || seen.load(Ordering::Relaxed).then_some(Gone::Stopping));
        assert!(check().is_ok());
        stopping.store(true, Ordering::Relaxed);
        std::thread::sleep(super::LOOK_EVERY * 2);
        let _wanted = while_wanted(|| true);
        assert!(check().is_err(), "a stopping process answers nobody");
        let _hold = hold();
        assert!(check().is_ok());
    }

    #[test]
    fn a_stop_after_the_caller_left_ends_what_only_the_caller_would_not() {
        let stopping = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&stopping);
        let _watch = watch(move || {
            Some(if seen.load(Ordering::Relaxed) {
                Gone::Stopping
            } else {
                Gone::Left
            })
        });
        let _wanted = while_wanted(|| true);
        assert!(check().is_ok(), "finished though its caller left");
        stopping.store(true, Ordering::Relaxed);
        std::thread::sleep(super::LOOK_EVERY * 2);
        assert!(check().is_err());
        assert_eq!(dropped(), Some(Gone::Stopping));
    }

    #[test]
    fn a_wait_nobody_will_signal_ends_when_the_caller_leaves() {
        let (never, signal) = (Mutex::new(true), Condvar::new());
        let since = Instant::now();
        let _watch =
            watch(move || (since.elapsed() > Duration::from_millis(120)).then_some(Gone::Left));
        let (guard, ended) = wait_while(&signal, never.lock().unwrap(), |waiting| *waiting);
        assert!(ended.is_err());
        assert!(*guard, "the condition never changed");
    }

    #[test]
    fn a_memo_wait_ends_when_the_caller_leaves_and_a_free_memo_is_taken() {
        let memo = Mutex::new(());
        let _watch = watch(|| Some(Gone::Left));
        assert!(
            crate::lock_memo_for_caller(&memo).is_ok(),
            "nothing to wait for"
        );
        let held = memo.lock().unwrap();
        std::thread::scope(|scope| {
            let left = scope.spawn(|| {
                let _watch = watch(|| Some(Gone::Left));
                crate::lock_memo_for_caller(&memo).map(drop)
            });
            let kind = left.join().unwrap().unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::ConnectionAborted);
        });
        drop(held);
    }

    #[test]
    fn watched_memo_waiter_wakes_on_release_before_later_unwatched_waiter() {
        let memo = &Mutex::new(Vec::<&'static str>::new());
        let held = crate::lock_memo(memo);
        let watched_queued = Arc::new(AtomicBool::new(false));
        let unwatched_queued = Arc::new(AtomicBool::new(false));
        let wq = Arc::clone(&watched_queued);
        let uq = Arc::clone(&unwatched_queued);
        std::thread::scope(|scope| {
            let watched = scope.spawn(move || {
                let _watch = watch(|| None);
                wq.store(true, Ordering::Release);
                let mut guard = crate::lock_memo_for_caller(memo).unwrap();
                guard.push("watched");
            });
            while !watched_queued.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            // Give the watched waiter time to park in the queue (and on the
            // old polling path, reach its 5 ms nap).
            std::thread::sleep(Duration::from_millis(40));

            let unwatched = scope.spawn(move || {
                uq.store(true, Ordering::Release);
                let mut guard = crate::lock_memo(memo);
                guard.push("unwatched");
            });
            while !unwatched_queued.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(20));

            drop(held);
            watched.join().unwrap();
            unwatched.join().unwrap();
        });
        assert_eq!(
            *memo.lock().unwrap(),
            vec!["watched", "unwatched"],
            "earlier watched waiter must not be starved by a later unwatched waiter"
        );
    }

    /// Round 5 Row 1: a write door with a spent (`Duration::ZERO`) budget must
    /// still acquire a free memo even when another waiter is queued on the
    /// stripe, and refuse with `WouldBlock` only when the mutex is actually
    /// held.
    #[test]
    fn zero_budget_lock_within_acquires_free_memo_even_with_queued_waiter() {
        let memo = Mutex::new(());
        let _queued = crate::enqueue_parked_waiter_for_test(&memo);
        assert!(
            crate::lock_within(&memo, Some(Duration::ZERO)).is_ok(),
            "free memo refused a zero-budget lock_within merely because a waiter was queued"
        );
        let _held = memo.lock().unwrap();
        assert_eq!(
            crate::lock_within(&memo, Some(Duration::ZERO))
                .map(drop)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock,
            "held memo must still refuse a zero-budget lock_within with WouldBlock"
        );
    }

    #[test]
    fn wait_timeout_while_ends_on_cancel_and_deadline() {
        let (state, signal) = (Mutex::new(true), Condvar::new());
        let started = Instant::now();
        let _watch = super::watch_every(Duration::from_millis(5), move || {
            (started.elapsed() >= Duration::from_millis(20)).then_some(Gone::Stopping)
        });
        let (guard, res) = super::wait_timeout_while(
            &signal,
            state.lock().unwrap(),
            Instant::now() + Duration::from_secs(2),
            |waiting| *waiting,
        );
        drop(guard);
        assert_eq!(
            res.expect_err("cancelled wait_timeout_while must return Err")
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert!(started.elapsed() < Duration::from_millis(500));

        // Under `hold()`, wait_timeout_while ignores cancellation and waits for deadline.
        let _hold = hold();
        let (guard, res) = super::wait_timeout_while(
            &signal,
            state.lock().unwrap(),
            Instant::now() + Duration::from_millis(25),
            |waiting| *waiting,
        );
        drop(guard);
        assert!(
            matches!(res, Ok(false)),
            "held wait_timeout_while must reach deadline; got {res:?}"
        );
    }
}
