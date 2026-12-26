//! Filesystem ownership of the §6.9 parsed snapshot.
//! The codec knows no paths on disk; registry owns scheduling and save ordering.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::WorkspaceEngine;
use crate::residency::catalog::{Slot, Slots};

const FILE: &str = "corpus.v1";

pub(crate) fn path(cache_root: &Path, workspace: &Path) -> PathBuf {
    cache::parsed_drawer_dir(cache_root, workspace).join(FILE)
}

/// The workspace's registered snapshot, opened for a restore, with its
/// drawer. `None` when the drawer is not this workspace's or holds no
/// readable snapshot.
fn open(cache_root: &Path, workspace: &Path) -> Option<(PathBuf, File)> {
    let dir = cache::parsed_drawer_dir(cache_root, workspace);
    let cache::Probe::Hit(sentinel) = cache::probe(&dir) else {
        return None;
    };
    if sentinel.workspace != workspace.to_string_lossy() {
        return None;
    }
    match File::open(dir.join(FILE)) {
        Ok(file) => Some((dir, file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            timing::say!(
                "parse-cache: cannot read {} ({e}); source fallback",
                workspace.display()
            );
            None
        }
    }
}

pub(crate) fn restore(
    cache_root: &Path,
    workspace: &Path,
    fresh: &model::Leaves,
) -> Option<parse_cache::snapshot::Restored> {
    let (dir, file) = open(cache_root, workspace)?;
    match parse_cache::snapshot::read(BufReader::new(file), workspace, fresh) {
        Ok(prior) => {
            let _ = cache::try_stamp_last_use(&dir);
            timing::say!(
                "parse-cache: {} — {} document(s) reusable, complete={}",
                workspace.display(),
                prior.docs.len(),
                prior.complete
            );
            Some(prior)
        }
        Err(e) => {
            timing::say!(
                "parse-cache: {} — {e}; source fallback",
                workspace.display()
            );
            None
        }
    }
}

/// A snapshot adopted into a residency generation's parts (merkle-spec §6.9,
/// restore under a host): the prior of a cold pass over slots.
#[derive(Debug)]
pub(crate) struct Adopted {
    slots: Slots,
    unserved: BTreeMap<String, String>,
    leaves: model::Leaves,
    index: Arc<model::CorpusIndex>,
    /// The saved engine stamp, never a statement about current disk.
    pub(crate) fingerprint: String,
    /// False after any damaged record or missing/invalid footer.
    pub(crate) complete: bool,
}

impl Adopted {
    /// These parts as the prior of the residency pass
    /// ([`crate::residency::catalog::update`]).
    pub(crate) fn as_prior(&self) -> fs::CorpusPrior<'_, Slots> {
        fs::CorpusPrior {
            docs: &self.slots,
            unserved: &self.unserved,
            leaves: &self.leaves,
            index: Some(&self.index),
        }
    }
}

/// [`restore`] under a residency host: streams bounded batches of raw records
/// from `corpus.v1` across a bounded worker pool (`2..=8` threads), where each
/// worker verifies record checksums, decodes one document at a time, retains
/// its raw backing, extracts slot descriptor facts, drops the parsed tree, and
/// batch-registers controller members (merkle-spec §6.9). First-valid-record-
/// per-digest order is preserved, duplicate-content paths each receive their
/// own `Arc<Slot>` (no intra-map sharing), and the name index is built in one
/// sorted pass.
///
/// # Errors
/// Propagates caller cancellation (`ConnectionAborted`) or closed-store abort
/// (`Interrupted`) directly so the caller does not fall back to a cold build;
/// missing, incompatible, or corrupt snapshots return `Ok(None)`.
#[expect(
    clippy::too_many_lines,
    reason = "bounded-batch reader/worker pipeline plus deterministic merge kept in one function so channel teardown and lock-free invariants stay visible"
)]
pub(crate) fn adopt(
    cache_root: &Path,
    workspace: &Path,
    fresh: &model::Leaves,
    host: &crate::residency::Host,
) -> io::Result<Option<Adopted>> {
    use parse_cache::snapshot::{Object, RawRecord};
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex, PoisonError};

    const BUF_READER_BYTES: usize = 256 * 1024;
    const BATCH_MAX_RECORDS: usize = 128;
    const BATCH_MAX_BYTES: usize = 2 * 1024 * 1024;

    enum WorkerItem {
        /// One distinct `Arc<Slot>` per path referencing this digest, so
        /// `GenerationMap::heap_bytes_isolated` sees zero intra-map sharing.
        Slots(Vec<Arc<Slot>>),
        Unserved(String),
    }
    type IndexedItem = (u64, [u8; 32], WorkerItem);

    struct QueueState {
        items: VecDeque<Vec<RawRecord>>,
        reader_done: bool,
        aborted: bool,
    }

    /// Bounded work queue with explicit abort wakeup in both directions:
    /// no thread ever holds the queue mutex while waiting on another thread,
    /// so reader cancellation, worker error, and worker panic unwind all wake
    /// both senders and receivers immediately with zero deadlock.
    struct BatchQueue {
        cap: usize,
        state: Mutex<QueueState>,
        not_empty: Condvar,
        not_full: Condvar,
    }

    impl BatchQueue {
        fn new(cap: usize) -> Self {
            Self {
                cap: cap.max(1),
                state: Mutex::new(QueueState {
                    items: VecDeque::with_capacity(cap.max(1)),
                    reader_done: false,
                    aborted: false,
                }),
                not_empty: Condvar::new(),
                not_full: Condvar::new(),
            }
        }

        fn push(&self, batch: Vec<RawRecord>) -> bool {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            while !state.aborted && state.items.len() >= self.cap {
                state = self
                    .not_full
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.aborted {
                return false;
            }
            state.items.push_back(batch);
            self.not_empty.notify_one();
            true
        }

        fn pop(&self) -> Option<Vec<RawRecord>> {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            while !state.aborted && !state.reader_done && state.items.is_empty() {
                state = self
                    .not_empty
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.aborted {
                return None;
            }
            let batch = state.items.pop_front()?;
            self.not_full.notify_one();
            Some(batch)
        }

        fn finish_reader(&self) {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.reader_done = true;
            self.not_empty.notify_all();
        }

        fn abort(&self) {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.aborted = true;
            state.items.clear();
            self.not_empty.notify_all();
            self.not_full.notify_all();
        }
    }

    /// RAII drop guard on each worker thread: if a worker unwinds from a
    /// panic, aborts the queue immediately so the reader and sibling workers
    /// wake and unwind cleanly instead of deadlocking `WarmFlight`.
    struct WorkerDrop<'a> {
        armed: bool,
        aborted: &'a AtomicBool,
        queue: &'a BatchQueue,
    }
    impl Drop for WorkerDrop<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.aborted.store(true, Ordering::Release);
                self.queue.abort();
            }
        }
    }

    let Some((dir, file)) = open(cache_root, workspace) else {
        return Ok(None);
    };
    // A non-UTF-8 name is integrity-covered but never parsed or served: its
    // leaf alone is the whole member.
    let mut leaves = Vec::with_capacity(fresh.len());
    let mut paths: HashMap<[u8; 32], Vec<&str>> = HashMap::with_capacity(fresh.len());
    for (path, digest) in fresh {
        match path.to_str() {
            Some(name) => paths.entry(*digest).or_default().push(name),
            None => {
                leaves.push((path.clone(), *digest));
            }
        }
    }
    let wanted: HashSet<[u8; 32]> = paths.keys().copied().collect();

    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get().clamp(2, 8))
        .min(wanted.len().max(1));
    let queue = BatchQueue::new(workers * 2);
    let all_sound = AtomicBool::new(true);
    let aborted = AtomicBool::new(false);
    let abort_err: Mutex<Option<io::Error>> = Mutex::new(None);
    let asker = fs::caller::asker();

    let (scanned, mut worker_items) = std::thread::scope(|scope| {
        // Arm before spawning workers so a panic in `scope.spawn`,
        // `scan_raw_batches`, or `asker.check()` aborts the queue before
        // `std::thread::scope` joins already-spawned workers parked in `pop()`.
        let mut reader_guard = WorkerDrop {
            armed: true,
            aborted: &aborted,
            queue: &queue,
        };
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let queue = &queue;
                let paths = &paths;
                let all_sound = &all_sound;
                let aborted = &aborted;
                let abort_err = &abort_err;
                let asker = &asker;
                scope.spawn(move || {
                    let mut guard = WorkerDrop {
                        armed: true,
                        aborted,
                        queue,
                    };
                    let mut out: Vec<IndexedItem> = Vec::new();
                    let mut pending_groups: Vec<(
                        u64,
                        [u8; 32],
                        usize,
                        crate::residency::catalog::SlotFacts,
                    )> = Vec::with_capacity(BATCH_MAX_RECORDS);
                    let mut pending_sources: Vec<Arc<dyn model::bytes::ByteSource>> =
                        Vec::with_capacity(BATCH_MAX_RECORDS);
                    while let Some(batch) = queue.pop() {
                        if let Err(gone) = asker.check() {
                            aborted.store(true, Ordering::Release);
                            let mut err_slot =
                                abort_err.lock().unwrap_or_else(PoisonError::into_inner);
                            if err_slot.is_none() {
                                *err_slot = Some(gone);
                            }
                            queue.abort();
                            break;
                        }
                        pending_groups.clear();
                        pending_sources.clear();
                        let mut batch_failed = false;
                        for rec in batch {
                            if aborted.load(Ordering::Acquire) {
                                batch_failed = true;
                                break;
                            }
                            let Some(decoded) = parse_cache::snapshot::verify_and_decode(&rec)
                            else {
                                all_sound.store(false, Ordering::Relaxed);
                                continue;
                            };
                            match decoded {
                                None => {}
                                Some(Object::Unserved(why)) => {
                                    out.push((rec.seq, rec.digest, WorkerItem::Unserved(why)));
                                }
                                Some(Object::Doc(doc)) => {
                                    let copies = paths.get(&rec.digest).map_or(0, Vec::len);
                                    if copies == 0 {
                                        continue;
                                    }
                                    match host.store.retain_verified(doc.raw.as_bytes(), rec.digest)
                                    {
                                        Ok(handle) => {
                                            let facts =
                                                crate::residency::catalog::extract_slot_facts(&doc);
                                            drop(doc);
                                            pending_groups
                                                .push((rec.seq, rec.digest, copies, facts));
                                            let shared: Arc<dyn model::bytes::ByteSource> =
                                                Arc::new(handle);
                                            for _ in 0..copies {
                                                pending_sources.push(Arc::clone(&shared));
                                            }
                                        }
                                        Err(e) => {
                                            aborted.store(true, Ordering::Release);
                                            let mut err_slot = abort_err
                                                .lock()
                                                .unwrap_or_else(PoisonError::into_inner);
                                            if err_slot.is_none() {
                                                *err_slot = Some(e);
                                            }
                                            queue.abort();
                                            batch_failed = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if batch_failed {
                            break;
                        }
                        if !pending_sources.is_empty() {
                            let sources = std::mem::replace(
                                &mut pending_sources,
                                Vec::with_capacity(BATCH_MAX_RECORDS),
                            );
                            let mut members = host.controller.retain_batch(sources).into_iter();
                            for (seq, digest, copies, facts) in pending_groups.drain(..) {
                                let mut group = Vec::with_capacity(copies);
                                let mut facts = Some(facts);
                                for idx in 0..copies {
                                    let member = members
                                        .next()
                                        .expect("retain_batch returned one member per source");
                                    let slot_facts = if idx + 1 == copies {
                                        facts.take().expect("last copy owns SlotFacts")
                                    } else {
                                        facts.as_ref().expect("SlotFacts present").clone()
                                    };
                                    group.push(Arc::new(Slot::from_facts(slot_facts, member)));
                                }
                                out.push((seq, digest, WorkerItem::Slots(group)));
                            }
                        }
                    }
                    // Clean exit (EOF or coordinated abort already recorded).
                    guard.armed = false;
                    out
                })
            })
            .collect();

        let reader_res = parse_cache::snapshot::scan_raw_batches(
            BufReader::with_capacity(BUF_READER_BYTES, file),
            workspace,
            &wanted,
            BATCH_MAX_RECORDS,
            BATCH_MAX_BYTES,
            || {
                if aborted.load(Ordering::Acquire) {
                    return true;
                }
                if let Err(gone) = asker.check() {
                    aborted.store(true, Ordering::Release);
                    let mut err_slot = abort_err.lock().unwrap_or_else(PoisonError::into_inner);
                    if err_slot.is_none() {
                        *err_slot = Some(gone);
                    }
                    queue.abort();
                    return true;
                }
                false
            },
            |batch| {
                if queue.push(batch) {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "adopt queue aborted",
                    ))
                }
            },
        );
        // Signal EOF so workers finish draining and exit.
        queue.finish_reader();
        reader_guard.armed = false;

        let mut merged = Vec::with_capacity(wanted.len());
        for handle in handles {
            match handle.join() {
                Ok(items) => merged.extend(items),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        (reader_res, merged)
    });

    if aborted.load(Ordering::Acquire) {
        let err = abort_err
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| io::Error::other("adopt aborted"));
        if matches!(
            err.kind(),
            io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
        ) {
            return Err(err);
        }
        timing::say!(
            "parse-cache: {} — {err}; source fallback",
            workspace.display()
        );
        return Ok(None);
    }

    match scanned {
        Ok(scanned) => {
            let complete = scanned.complete && all_sound.load(Ordering::Acquire);
            // Preserve exact first-valid-record-per-digest order across workers.
            worker_items.sort_unstable_by_key(|(seq, _, _)| *seq);
            let mut adopted_digests: HashSet<[u8; 32]> = HashSet::with_capacity(worker_items.len());
            let mut slots = Vec::with_capacity(fresh.len());
            let mut unserved = BTreeMap::new();
            for (_, digest, item) in worker_items {
                if !adopted_digests.insert(digest) {
                    continue;
                }
                let Some(names) = paths.get(&digest) else {
                    continue;
                };
                match item {
                    WorkerItem::Slots(group) => {
                        for (name, slot) in names.iter().zip(group) {
                            slots.push(((*name).to_owned(), slot));
                            leaves.push((PathBuf::from(*name), digest));
                        }
                    }
                    WorkerItem::Unserved(why) => {
                        for name in names {
                            unserved.insert((*name).to_owned(), why.clone());
                            leaves.push((PathBuf::from(*name), digest));
                        }
                    }
                }
            }
            let _ = cache::try_stamp_last_use(&dir);
            let docs_reusable = slots.len();
            timing::say!(
                "parse-cache: {} — {} document(s) reusable, complete={}",
                workspace.display(),
                docs_reusable,
                complete
            );
            // Sort slots & leaves in parallel, then build CorpusIndex and
            // GenerationMaps in one sorted bottom-up pass (merkle-spec §6.8/§6.9).
            std::thread::scope(|scope| {
                let sort_leaves = scope.spawn(|| {
                    leaves.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                });
                slots.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                let _ = sort_leaves.join();
            });
            let mut index = model::CorpusIndex::from_sorted_aliases(
                slots
                    .iter()
                    .map(|(name, slot)| (name.as_str(), slot.aliases())),
            );
            let domain = fs::domain::Domain::load(&fs::WorkspaceRoot(workspace.to_path_buf()))?;
            index.set_secondary_prefixes(domain.secondary_prefixes());
            let (slots_map, leaves_map) = std::thread::scope(|scope| {
                let build_leaves = scope.spawn(|| leaves.into_iter().collect::<model::Leaves>());
                let slots_map: Slots = slots.into_iter().collect();
                let leaves_map = build_leaves
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p));
                (slots_map, leaves_map)
            });
            Ok(Some(Adopted {
                slots: slots_map,
                unserved,
                leaves: leaves_map,
                index: Arc::new(index),
                fingerprint: scanned.fingerprint,
                complete,
            }))
        }
        Err(e) => {
            timing::say!(
                "parse-cache: {} — {e}; source fallback",
                workspace.display()
            );
            Ok(None)
        }
    }
}

/// Wraps a writer so a long snapshot save checks [`fs::caller::check`]
/// (internally throttled to every 50 ms) and aborts cleanly on daemon stop
/// instead of holding the singleton lock across a multi-gigabyte rewrite.
struct CancelWriter<'a, W>(&'a mut W);

impl<W: Write> Write for CancelWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        fs::caller::check()?;
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        fs::caller::check()?;
        self.0.flush()
    }
}

/// Called under the registry's single persistence gate, outside every request
/// mutex. One active engine pin, one encoded document buffer, one atomic file.
/// A generation that owns its documents encodes each of them; one built under
/// a residency host copies the records of the snapshot it replaces and parses
/// only the members none covers, from their retained backing and outside the
/// allowance (merkle-spec §6.9, saving under a host).
/// Returns the documents the snapshot holds, `None` when the drawer is busy.
pub(crate) fn save(
    cache_root: &Path,
    workspace: &Path,
    engine: &WorkspaceEngine,
) -> io::Result<Option<usize>> {
    let dir = cache::parsed_drawer_dir(cache_root, workspace);
    let Some(_) = cache::try_register(&dir, workspace)? else {
        return Ok(None);
    };
    let cache::Probe::Hit(sentinel) = cache::probe(&dir) else {
        return Err(io::Error::other(
            "parsed drawer has no compatible registration",
        ));
    };
    if sentinel.workspace != workspace.to_string_lossy() {
        return Err(io::Error::other("parsed drawer workspace mismatch"));
    }
    let result = crate::cache_io::write(&dir, FILE, |output| {
        let mut output = CancelWriter(output);
        if let Some(docs) = engine.eager_docs() {
            return parse_cache::snapshot::write(
                &mut output,
                workspace,
                &engine.at_fingerprint.0,
                docs,
                &engine.unserved,
                &engine.leaves,
            );
        }
        let prior = File::open(dir.join(FILE)).ok().map(BufReader::new);
        let written = parse_cache::snapshot::rewrite(
            &mut output,
            workspace,
            &engine.at_fingerprint.0,
            &engine.unserved,
            &engine.leaves,
            prior,
            |path, digest| {
                engine
                    .retained_document(path, digest)
                    .as_ref()
                    .and_then(parse_cache::encode)
            },
        )?;
        Ok(written.carried + written.encoded)
    });
    if result.is_ok() {
        cache::try_stamp_last_use(&dir)?;
    }
    result.map(Some)
}

pub(crate) fn discard(cache_root: &Path, workspace: &Path) {
    if let Err(e) = std::fs::remove_file(path(cache_root, workspace))
        && e.kind() != io::ErrorKind::NotFound
    {
        timing::say!("parse-cache: cannot discard {} ({e})", workspace.display());
    }
}
