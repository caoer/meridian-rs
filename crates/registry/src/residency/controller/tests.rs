use super::*;
use crate::raw_store::RawStore;

#[test]
fn global_budget_sheds_unpinned_members_and_retries_after_last_pin() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let a = budget.retain(Arc::new(store.retain(b"# A\n\nold\n").unwrap()));
    let b = budget.retain(Arc::new(store.retain(b"# B\n\nnew\n").unwrap()));
    drop(a.pin(Access::Read, 131_072).unwrap());
    let pinned = b.pin(Access::Read, 131_072).unwrap();
    budget.set_limit(1);
    assert_eq!(a.phase(), Phase::Cold, "global limit did not shed member A");
    assert_eq!(b.phase(), Phase::Hot, "operation pin must protect member B");
    drop(pinned);
    assert_eq!(
        b.phase(),
        Phase::Cold,
        "last pin did not enforce the budget"
    );
    let old = a.pin(Access::Read, 131_072).unwrap();
    assert_eq!(old.document().unwrap().raw.as_str(), "# A\n\nold\n");
    drop(old);
    assert_eq!(a.phase(), Phase::Cold, "oversized transient became cached");
}

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    wake: Condvar,
}
impl Gate {
    fn enter(&self) {
        let mut state = lock(&self.state);
        state.0 = true;
        self.wake.notify_all();
        while !state.1 {
            state = self.wake.wait(state).unwrap();
        }
    }
    fn entered(&self) -> bool {
        let (state, _) = self
            .wake
            .wait_timeout_while(lock(&self.state), WAIT, |s| !s.0)
            .unwrap();
        state.0
    }
    fn release(&self) {
        lock(&self.state).1 = true;
        self.wake.notify_all();
    }
}

#[derive(Debug)]
struct Source {
    handle: crate::raw_store::RawHandle,
    reads: AtomicUsize,
    gate: Gate,
    fault: bool,
    panic: bool,
}
impl ByteSource for Source {
    fn identity(&self) -> ByteIdentity {
        self.handle.identity()
    }
    fn read(&self) -> io::Result<SharedBytes> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
            self.gate.enter();
            assert!(!self.panic, "injected controller load unwind");
            if self.fault {
                return Err(io::Error::other("controller source fault"));
            }
        }
        ByteSource::read(&self.handle)
    }
}
fn source(store: &RawStore, raw: &[u8], fault: bool, panic: bool) -> Arc<Source> {
    Arc::new(Source {
        handle: store.retain(raw).unwrap(),
        reads: AtomicUsize::new(0),
        gate: Gate::default(),
        fault,
        panic,
    })
}

#[test]
fn roots_and_generations_share_one_descriptor_and_body() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let source = source(&store, b"# Shared\n", false, false);
    source.gate.release();
    let a = budget.retain(source.clone());
    let b = budget.retain(source.clone());
    let left = a.pin(Access::Read, 131_072).unwrap();
    let right = b.pin(Access::Read, 131_072).unwrap();
    assert!(std::ptr::eq(
        left.document().unwrap(),
        right.document().unwrap()
    ));
    assert_eq!(budget.report().members, 1);
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    drop(a);
    drop(b);
    drop(left);
    assert_eq!(budget.report().members, 1);
    drop(right);
    assert_eq!(budget.report().members, 0);
    assert_eq!(budget.report().raw, 0);
    assert_eq!(budget.report().bodies, 0);
}

#[test]
fn read_recency_is_global_and_scans_do_not_heat_it() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let a = budget.retain(Arc::new(store.retain(b"# A\n").unwrap()));
    let b = budget.retain(Arc::new(store.retain(b"# B\n").unwrap()));
    let c = budget.retain(Arc::new(store.retain(b"# C\n").unwrap()));
    for member in [&a, &b, &c] {
        drop(member.pin(Access::Read, 131_072).unwrap());
    }
    drop(a.pin(Access::Read, 0).unwrap());
    drop(b.pin(Access::Scan, 0).unwrap());
    let before = budget.report();
    let body = lock(&budget.0.ledger).rows[&b.key].body;
    let raw = lock(&budget.0.ledger).raw.values().next().unwrap().bytes;
    budget.set_limit(before.total - body - raw);
    assert_eq!(b.phase(), Phase::Cold);
    assert_eq!(a.phase(), Phase::Hot);
    assert_eq!(c.phase(), Phase::Hot);
    assert_eq!(budget.report().overage, 0);
}

#[test]
fn raw_lease_survives_descriptor_destruction_and_is_charged_once() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let source = source(&store, b"# Raw\n", false, false);
    source.gate.release();
    let member = budget.retain(source.clone());
    let pin = member.pin(Access::Read, 131_072).unwrap();
    let raw = pin.raw();
    let twin = raw.clone();
    let charge = budget.report().raw;
    drop(pin);
    budget.set_limit(1);
    assert_eq!(member.phase(), Phase::Cold);
    assert_eq!(budget.report().raw, charge);
    let next = member.pin(Access::Read, 131_072).unwrap();
    assert_eq!(next.raw().allocation_id(), raw.allocation_id());
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    drop(next);
    drop(member);
    drop(raw);
    assert_eq!(budget.report().members, 0);
    assert_eq!(budget.report().raw, charge);
    assert_eq!(twin.bytes(), b"# Raw\n");
    drop(twin);
    assert_eq!(budget.report().raw, 0);
}

/// A load refused for room leaves the ledger's tables as it found them. The
/// limit is the exact total, so any capacity its turn kept would show as
/// overage; the pinned members cross the raw table's growth points.
#[test]
fn a_refused_load_keeps_no_table_capacity() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let mut held = Vec::new();
    for n in 0..30 {
        // Bodies far larger than a table, so the one-byte load is never
        // oversized and takes no serialized slot.
        let raw = format!("# Held {n}\n\n{}", "a paragraph\n\n".repeat(64));
        let member = budget.retain(Arc::new(store.retain(raw.as_bytes()).unwrap()));
        held.push(member.pin(Access::Read, 131_072).unwrap());
        let refused = budget.retain(Arc::new(
            store.retain(format!("# Refused {n}\n").as_bytes()).unwrap(),
        ));
        budget.set_limit(budget.report().total);
        assert!(matches!(
            refused.pin(Access::Read, 1),
            Err(Error::Admission(AdmissionError::Busy))
        ));
        assert_eq!(
            budget.report().overage,
            0,
            "the load refused beside {} pinned members grew the ledger",
            held.len()
        );
        budget.set_limit(0);
    }
}

#[test]
fn reservations_and_floor_overflow_do_not_wrap_or_disappear_early() {
    let budget = Controller::new(0);
    let huge = budget.charge_floor(usize::MAX).unwrap();
    let small = budget.charge_floor(71).unwrap();
    budget.set_limit(usize::MAX);
    assert!(budget.report().floor_overage >= 71);
    assert!(matches!(budget.reserve(1), Err(AdmissionError::Busy)));
    drop(huge);
    assert!(budget.report().floor >= 71);
    budget.set_limit(0);
    let reservation = budget.reserve(1024).unwrap();
    let clone = reservation.clone();
    assert_eq!(budget.report().reserved, 1024);
    drop(reservation);
    assert_eq!(budget.report().reserved, 1024);
    drop(clone);
    drop(small);
    assert_eq!(budget.report().reserved, 0);
    assert_eq!(budget.report().reservations, 0);
}

#[test]
fn oversized_transient_excludes_other_cold_loads_until_last_pin() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(1);
    let a = budget.retain(Arc::new(store.retain(b"# A\n").unwrap()));
    let b = budget.retain(Arc::new(store.retain(b"# B\n").unwrap()));
    let pin = a.pin(Access::Read, 131_072).unwrap();
    let clone = pin.clone();
    assert!(budget.report().transient);
    assert!(matches!(
        b.pin(Access::Read, 131_072),
        Err(Error::Admission(AdmissionError::Waiting))
    ));
    drop(pin);
    assert!(budget.report().transient);
    drop(clone);
    assert!(!budget.report().transient);
    assert_eq!(a.phase(), Phase::Cold);
    drop(b.pin(Access::Read, 131_072).unwrap());
    assert_eq!(b.phase(), Phase::Cold);
}

#[test]
fn failed_error_keeps_its_wave_reserved_until_the_error_is_released() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let source = source(&store, b"# Fault\n", true, false);
    source.gate.release();
    let member = budget.retain(source);
    let failure = member.pin(Access::Read, 131_072).unwrap_err();
    assert!(
        matches!(&failure, Error::Load(error) if matches!(error.error(), LoadError::Hydration(_)))
    );
    assert_eq!(member.phase(), Phase::Cold);
    assert_eq!(budget.report().reserved, 131_072);
    drop(failure);
    assert_eq!(budget.report().reserved, 0);
    drop(member.pin(Access::Read, 131_072).unwrap());
}

#[test]
fn unwind_clears_controller_call_and_reservation_bookkeeping() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(1);
    let source = source(&store, b"# Panic\n", false, true);
    source.gate.release();
    let member = budget.retain(source);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || member.pin(Access::Read, 131_072)
        ))
        .is_err()
    );
    assert_eq!(budget.report().reserved, 0);
    assert!(!budget.report().transient);
    drop(member.pin(Access::Read, 131_072).unwrap());
    assert_eq!(member.phase(), Phase::Cold);
}

#[test]
fn underdeclared_peak_is_explicit_and_cannot_leave_an_unbudgeted_cache() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Too large\n").unwrap()));
    assert!(
        matches!(member.pin_once(Access::Read, 1), Err(Error::PeakExceeded { reserved: 1, observed }) if observed > 1)
    );
    assert_eq!(member.phase(), Phase::Cold);
    assert!(budget.report().peak_shortfall > 0);
    assert_eq!(budget.report().peak_overruns, 1);
    assert_eq!(budget.report().raw, 0);
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().reserved, 0);
}

#[test]
fn retirement_stays_charged_while_the_local_slot_is_already_cold() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Retire\n").unwrap()));
    drop(member.pin(Access::Read, 131_072).unwrap());
    let before = budget.report();
    let gate = Arc::new(Gate::default());
    let worker = {
        let budget = budget.clone();
        let gate = gate.clone();
        thread::spawn(move || {
            budget.shed_one_with(true, |resident, ticket| {
                resident.shed_with(ticket, || gate.enter())
            })
        })
    };
    let entered = gate.entered();
    let (tx, rx) = mpsc::channel();
    let observer = {
        let budget = budget.clone();
        let member = member.clone();
        thread::spawn(move || {
            let report = budget.report();
            let cold = member.phase() == Phase::Cold;
            let busy = matches!(
                member.pin(Access::Read, 131_072),
                Err(Error::Admission(AdmissionError::Retiring))
            );
            tx.send((report, cold, busy)).unwrap();
        })
    };
    let result = rx.recv_timeout(WAIT);
    gate.release();
    let shed = worker.join().unwrap();
    observer.join().unwrap();
    assert!(entered);
    assert!(shed);
    let (during, cold, busy) = result.unwrap();
    assert!(cold && busy);
    assert_eq!(during.bodies, before.bodies);
    assert_eq!(during.raw, before.raw);
    assert!(during.retiring >= before.bodies);
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().raw, 0);
}

#[test]
fn concurrent_callers_share_one_load_reservation_and_source_read() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let source = source(&store, b"# Flight\n", false, false);
    let member = budget.retain(source.clone());
    let workers: Vec<_> = (0..5)
        .map(|_| {
            let member = member.clone();
            thread::spawn(move || member.pin(Access::Read, 131_072))
        })
        .collect();
    let entered = source.gate.entered();
    let deadline = Instant::now() + WAIT;
    let mut joined = false;
    while Instant::now() < deadline {
        if lock(&budget.0.ledger).rows[&member.key]
            .resident
            .snapshot()
            .waiters
            == 4
        {
            joined = true;
            break;
        }
        thread::yield_now();
    }
    let during = budget.report();
    source.gate.release();
    let pins: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap().unwrap())
        .collect();
    assert!(entered && joined);
    assert_eq!(during.reserved, 131_072);
    assert_eq!(during.reservations, 1);
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    assert_eq!(budget.report().reserved, 0);
    for pin in &pins {
        assert!(std::ptr::eq(
            pin.document().unwrap(),
            pins[0].document().unwrap()
        ));
    }
}

#[test]
fn an_oversized_raw_lease_keeps_exclusive_admission_after_its_tree_is_shed() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(1);
    let source_a = source(&store, b"# A\n", false, false);
    source_a.gate.release();
    let a = budget.retain(source_a.clone());
    let b = budget.retain(Arc::new(store.retain(b"# B\n").unwrap()));
    let pin = a.pin(Access::Read, 131_072).unwrap();
    let raw = pin.raw();
    drop(pin);
    assert_eq!(a.phase(), Phase::Cold);
    assert!(
        budget.report().transient,
        "raw use ended transient admission too early"
    );
    assert!(matches!(
        b.pin(Access::Read, 131_072),
        Err(Error::Admission(AdmissionError::Waiting))
    ));
    drop(a);
    assert!(budget.report().transient);
    let same = budget.retain(source_a.clone());
    let reloaded = same.pin(Access::Read, 131_072).unwrap();
    assert_eq!(reloaded.raw().allocation_id(), raw.allocation_id());
    assert_eq!(source_a.reads.load(Ordering::SeqCst), 1);
    drop(reloaded);
    drop(same);
    assert!(budget.report().transient);
    drop(raw);
    assert!(!budget.report().transient);
    drop(b.pin(Access::Read, 131_072).unwrap());
}

#[test]
fn pending_same_version_admissions_share_one_reservation_before_local_loading() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Pending\n").unwrap()));
    // Hold each pin caller exactly between admission and begin's second lock.
    let first = budget.admit(Some(member.key), 131_072, 0).unwrap();
    let second = budget.admit(Some(member.key), 131_072, 0).unwrap();
    assert_eq!(
        budget.report().reserved,
        131_072,
        "pending callers reserved the same wave twice"
    );
    drop(first);
    drop(second);
    assert_eq!(budget.report().reserved, 0);
    drop(member.pin(Access::Read, 131_072).unwrap());
}

#[test]
fn ordinary_admission_refuses_before_io_when_staging_occupies_allowance() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let source = source(&store, b"# Admission\n", false, false);
    source.gate.release();
    let member = budget.retain(source.clone());
    budget.set_limit(budget.report().floor + 327_680);
    let occupied = budget.reserve(262_144).unwrap();
    assert!(matches!(
        member.pin(Access::Read, 131_072),
        Err(Error::Admission(AdmissionError::Busy))
    ));
    assert_eq!(source.reads.load(Ordering::SeqCst), 0);
    drop(occupied);
    let pin = member.pin(Access::Read, 131_072).unwrap();
    assert!(!budget.report().transient);
    assert_eq!(budget.report().overage, 0);
    drop(pin);
    assert_eq!(member.phase(), Phase::Hot);
}

#[test]
fn retirement_unwind_reconciles_only_after_retired_value_destruction() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Retirement unwind\n").unwrap()));
    drop(member.pin(Access::Read, 131_072).unwrap());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        budget.shed_one_with(true, |resident, ticket| {
            resident.shed_with(ticket, || panic!("retirement unwind"))
        })
    }));
    assert!(result.is_err());
    assert_eq!(member.phase(), Phase::Cold);
    assert_eq!(budget.report().retiring, 0);
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().raw, 0);
    drop(member.pin(Access::Read, 131_072).unwrap());
}

#[derive(Debug)]
struct DroppingSource {
    handle: crate::raw_store::RawHandle,
    gate: Arc<Gate>,
    panic: bool,
}
impl ByteSource for DroppingSource {
    fn identity(&self) -> ByteIdentity {
        self.handle.identity()
    }
    fn read(&self) -> io::Result<SharedBytes> {
        ByteSource::read(&self.handle)
    }
}
impl Drop for DroppingSource {
    fn drop(&mut self) {
        self.gate.enter();
        assert!(!self.panic, "descriptor destructor unwind");
    }
}

#[test]
fn descriptor_charge_survives_blocking_source_destruction_outside_ledger_lock() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let gate = Arc::new(Gate::default());
    let member = budget.retain(Arc::new(DroppingSource {
        handle: store.retain(b"# Drop\n").unwrap(),
        gate: gate.clone(),
        panic: false,
    }));
    drop(member.pin(Access::Read, 131_072).unwrap());
    let before = budget.report();
    let worker = thread::spawn(move || drop(member));
    let entered = gate.entered();
    let (tx, rx) = mpsc::channel();
    let observer = {
        let budget = budget.clone();
        thread::spawn(move || tx.send(budget.report()).unwrap())
    };
    let during = rx.recv_timeout(WAIT);
    gate.release();
    worker.join().unwrap();
    observer.join().unwrap();
    assert!(entered);
    let during = during.unwrap();
    assert_eq!(during.members, 0);
    assert_eq!(during.bodies, before.bodies);
    assert_eq!(during.raw, before.raw);
    assert!(during.retiring > before.bodies);
    assert_eq!(budget.report().retiring, 0);
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().raw, 0);
}

#[test]
fn descriptor_destructor_unwind_releases_its_charge_after_all_fields_drop() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let gate = Arc::new(Gate::default());
    gate.release();
    let member = budget.retain(Arc::new(DroppingSource {
        handle: store.retain(b"# Drop panic\n").unwrap(),
        gate,
        panic: true,
    }));
    drop(member.pin(Access::Read, 131_072).unwrap());
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(member))).is_err());
    assert_eq!(budget.report().members, 0);
    assert_eq!(budget.report().retiring, 0);
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().raw, 0);
}

#[test]
fn prepared_call_cancellation_settles_its_selected_flight_before_releasing_reservation() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(1);
    let source = source(&store, b"# Prepared\n", false, false);
    source.gate.release();
    let member = budget.retain(source.clone());
    let owner = member.begin(Access::Read, 131_072).unwrap();
    let mut follower = member.begin(Access::Read, 131_072).unwrap();
    assert_eq!(member.phase(), Phase::Loading);
    assert_eq!(source.reads.load(Ordering::SeqCst), 0);
    assert_eq!(budget.report().reserved, 131_072);
    drop(owner);
    assert_eq!(member.phase(), Phase::Cold);
    assert_eq!(budget.report().reserved, 131_072);
    let fault = follower.resolve().unwrap_err();
    assert!(matches!(fault.as_ref(), LoadError::Abandoned));
    drop(fault);
    drop(follower);
    assert_eq!(budget.report().reserved, 0);
    assert!(!budget.report().transient);
    drop(member.pin(Access::Read, 131_072).unwrap());
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
}

#[test]
fn prepared_waiter_cancellation_removes_its_waiter_and_preserves_loader_budget() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(1);
    let source = source(&store, b"# Cancel waiter\n", false, false);
    source.gate.release();
    let member = budget.retain(source.clone());
    let mut owner = member.begin(Access::Read, 131_072).unwrap();
    let follower = member.begin(Access::Read, 131_072).unwrap();
    assert_eq!(
        lock(&budget.0.ledger).rows[&member.key]
            .resident
            .snapshot()
            .waiters,
        1
    );
    drop(follower);
    assert_eq!(
        lock(&budget.0.ledger).rows[&member.key]
            .resident
            .snapshot()
            .waiters,
        0
    );
    assert_eq!(budget.report().reserved, 131_072);
    drop(owner.resolve().unwrap());
    drop(owner);
    assert_eq!(budget.report().reserved, 0);
    assert_eq!(member.phase(), Phase::Cold);
}

#[test]
fn prepared_call_owns_its_descriptor_until_all_local_fields_have_dropped() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Deferred\n").unwrap()));
    let call = member.begin(Access::Read, 131_072).unwrap();
    drop(member);
    assert_eq!(budget.report().members, 1);
    drop(call);
    assert_eq!(budget.report().members, 0);
    assert_eq!(budget.report().reserved, 0);
    assert_eq!(budget.report().retiring, 0);
}

#[test]
fn duplicate_source_destructor_unwind_does_not_leak_a_member_reference() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::new(0);
    let member = budget.retain(Arc::new(store.retain(b"# Duplicate\n").unwrap()));
    let gate = Arc::new(Gate::default());
    gate.release();
    let duplicate = Arc::new(DroppingSource {
        handle: store.retain(b"# Duplicate\n").unwrap(),
        gate,
        panic: true,
    });
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| budget.retain(duplicate)))
            .is_err()
    );
    drop(member);
    assert_eq!(budget.report().members, 0);
}

#[test]
fn body_cap_sheds_unpinned_bodies_in_lru_order_and_protects_pinned() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let budget = Controller::with_body_cap(32 << 30, 0);
    let a = budget.retain(Arc::new(store.retain(b"# A\n\nbody alpha\n").unwrap()));
    let b = budget.retain(Arc::new(store.retain(b"# B\n\nbody bravo\n").unwrap()));
    let c = budget.retain(Arc::new(store.retain(b"# C\n\nbody charl\n").unwrap()));

    // Measure one cached member's reclaimable footprint (body + sole-owned raw)
    // and cap the cache to hold one member at a time while limit stays 32 GiB.
    drop(a.pin(Access::Read, 131_072).unwrap());
    let one_member = usize::try_from(lock(&budget.0.ledger).reclaimable_bytes).unwrap();
    assert!(one_member > 0);
    budget.set_body_cap(one_member);
    assert_eq!(budget.report().body_cap, one_member);
    assert_eq!(a.phase(), Phase::Hot);

    // A second Read sheds the LRU member (A) even though total is far below limit.
    drop(b.pin(Access::Read, 131_072).unwrap());
    assert_eq!(a.phase(), Phase::Cold, "LRU member A shed above body_cap");
    assert_eq!(b.phase(), Phase::Hot, "newer Read member B stays hot");
    assert!(
        lock(&budget.0.ledger).reclaimable_bytes <= one_member as u128,
        "reclaimable bodies stay within body_cap"
    );
    assert_eq!(budget.report().overage, 0);

    // A Scan links at the cold end and sheds before the warmer Read member B.
    drop(c.pin(Access::Scan, 131_072).unwrap());
    assert_eq!(c.phase(), Phase::Cold, "Scan body sheds before warmer Read");
    assert_eq!(b.phase(), Phase::Hot, "warmer Read B survives Scan");

    // An active Pin is protected even above body_cap; dropping it triggers trim.
    let pinned_a = a.pin(Access::Read, 131_072).unwrap();
    assert_eq!(a.phase(), Phase::Hot);
    assert_eq!(b.phase(), Phase::Hot);
    assert!(budget.report().pinned > 0);
    drop(pinned_a);
    assert_eq!(b.phase(), Phase::Cold, "older Read B shed when A unpins");
    assert_eq!(a.phase(), Phase::Hot, "most-recent Read A stays hot");

    // A body larger than body_cap (still within limit) serves while pinned and
    // sheds immediately when its last pin drops.
    budget.set_body_cap(1);
    assert_eq!(
        a.phase(),
        Phase::Cold,
        "lowering body_cap sheds immediately"
    );
    let pin = a.pin(Access::Read, 131_072).unwrap();
    assert_eq!(pin.document().unwrap().raw.as_str(), "# A\n\nbody alpha\n");
    assert_eq!(a.phase(), Phase::Hot);
    drop(pin);
    assert_eq!(
        a.phase(),
        Phase::Cold,
        "oversized-for-body-cap sheds on drop"
    );

    // Setting body_cap to 0 disables the separate cap.
    budget.set_body_cap(0);
    drop(a.pin(Access::Read, 131_072).unwrap());
    drop(b.pin(Access::Read, 131_072).unwrap());
    assert_eq!(a.phase(), Phase::Hot);
    assert_eq!(b.phase(), Phase::Hot);
}

#[test]
fn body_cap_counts_sole_owned_raw_and_trims_when_raw_pin_drops() {
    let parent = tempfile::tempdir().unwrap();
    let store = RawStore::new(parent.path()).unwrap();
    let prose = "plain prose line without headings or links\n".repeat(1500);
    let budget = Controller::with_body_cap(32 << 30, 0);
    let member = budget.retain(Arc::new(store.retain(prose.as_bytes()).unwrap()));

    let pin = member
        .pin(
            Access::Read,
            crate::residency::load_peak(prose.len() as u64),
        )
        .unwrap();
    let raw_pin = pin.raw();
    drop(pin);

    let (body_only, raw_bytes) = {
        let state = lock(&budget.0.ledger);
        let row = &state.rows[&member.key];
        let raw_bytes = state.raw[&row.raw.unwrap()].bytes;
        (row.body, raw_bytes)
    };
    assert!(
        raw_bytes > body_only,
        "prose fixture should be raw-dominated: raw={raw_bytes} body={body_only}"
    );

    // Cap sits above body_only but below body_only + raw_bytes: while RawPin
    // shares ownership of raw, shedding would only free body_only (<= cap), so
    // the body stays hot until RawPin drops and raw becomes reclaimable too.
    let cap = body_only + raw_bytes / 2;
    budget.set_body_cap(cap);
    assert_eq!(member.phase(), Phase::Hot);

    drop(raw_pin);
    assert_eq!(
        member.phase(),
        Phase::Cold,
        "dropping RawPin makes sole-owned raw reclaimable and triggers body_cap trim"
    );
    assert_eq!(budget.report().bodies, 0);
    assert_eq!(budget.report().raw, 0);
}

mod review_regressions;

mod migration_regressions;

mod overrun;

mod admission_order;
