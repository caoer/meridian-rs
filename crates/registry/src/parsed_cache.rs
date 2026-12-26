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
/// per-digest order is preserved, and the name index is built in one sorted
/// pass. `None` when there is no usable snapshot or a slot cannot be published.
#[expect(
    clippy::too_many_lines,
    reason = "bounded-batch reader/worker pipeline plus deterministic merge kept in one function so channel teardown and lock-free invariants stay visible"
)]
pub(crate) fn adopt(
    cache_root: &Path,
    workspace: &Path,
    fresh: &model::Leaves,
    host: &crate::residency::Host,
) -> Option<Adopted> {
    use parse_cache::snapshot::{Object, RawRecord};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError, mpsc};

    const BUF_READER_BYTES: usize = 256 * 1024;
    const BATCH_MAX_RECORDS: usize = 128;
    const BATCH_MAX_BYTES: usize = 2 * 1024 * 1024;

    enum WorkerItem {
        Slot(Arc<Slot>),
        Unserved(String),
    }
    type IndexedItem = (u64, [u8; 32], WorkerItem);

    let (dir, file) = open(cache_root, workspace)?;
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
    let (tx, rx) = mpsc::sync_channel::<Vec<RawRecord>>(workers * 2);
    let rx = Mutex::new(Some(rx));
    let all_sound = AtomicBool::new(true);
    let aborted = AtomicBool::new(false);
    let abort_err: Mutex<Option<io::Error>> = Mutex::new(None);
    let asker = fs::caller::asker();

    let (scanned, mut worker_items) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let rx = &rx;
                let all_sound = &all_sound;
                let aborted = &aborted;
                let abort_err = &abort_err;
                let asker = &asker;
                scope.spawn(move || {
                    let mut out: Vec<IndexedItem> = Vec::new();
                    let mut pending_slots: Vec<(
                        u64,
                        [u8; 32],
                        crate::residency::catalog::SlotFacts,
                    )> = Vec::with_capacity(BATCH_MAX_RECORDS);
                    let mut pending_sources: Vec<Arc<dyn model::bytes::ByteSource>> =
                        Vec::with_capacity(BATCH_MAX_RECORDS);
                    loop {
                        if aborted.load(Ordering::Acquire) {
                            break;
                        }
                        let batch = {
                            let guard = rx.lock().unwrap_or_else(PoisonError::into_inner);
                            match guard.as_ref() {
                                Some(chan) => chan.recv().ok(),
                                None => None,
                            }
                        };
                        let Some(batch) = batch else {
                            break;
                        };
                        if let Err(gone) = asker.check() {
                            aborted.store(true, Ordering::Release);
                            *abort_err.lock().unwrap_or_else(PoisonError::into_inner) = Some(gone);
                            // Drop the receiver so the reader thread cannot block on `tx.send`.
                            *rx.lock().unwrap_or_else(PoisonError::into_inner) = None;
                            break;
                        }
                        pending_slots.clear();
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
                                    match host.store.retain_verified(doc.raw.as_bytes(), rec.digest)
                                    {
                                        Ok(handle) => {
                                            let facts =
                                                crate::residency::catalog::extract_slot_facts(&doc);
                                            drop(doc);
                                            pending_slots.push((rec.seq, rec.digest, facts));
                                            pending_sources.push(Arc::new(handle));
                                        }
                                        Err(e) => {
                                            aborted.store(true, Ordering::Release);
                                            *abort_err
                                                .lock()
                                                .unwrap_or_else(PoisonError::into_inner) = Some(e);
                                            *rx.lock().unwrap_or_else(PoisonError::into_inner) =
                                                None;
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
                            let members = host.controller.retain_batch(sources);
                            for ((seq, digest, facts), member) in
                                pending_slots.drain(..).zip(members)
                            {
                                let slot = Arc::new(Slot::from_facts(facts, member));
                                out.push((seq, digest, WorkerItem::Slot(slot)));
                            }
                        }
                    }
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
            |batch| {
                if aborted.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "adopt worker aborted",
                    ));
                }
                if let Err(gone) = asker.check() {
                    aborted.store(true, Ordering::Release);
                    *abort_err.lock().unwrap_or_else(PoisonError::into_inner) = Some(gone);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "adopt caller gone",
                    ));
                }
                tx.send(batch)
                    .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "adopt channel closed"))
            },
        );
        // Close channel so workers finish draining and exit.
        drop(tx);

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
        timing::say!(
            "parse-cache: {} — {err}; source fallback",
            workspace.display()
        );
        return None;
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
                    WorkerItem::Slot(slot) => {
                        for name in names {
                            slots.push(((*name).to_owned(), Arc::clone(&slot)));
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
            let index = model::CorpusIndex::from_sorted_aliases(
                slots
                    .iter()
                    .map(|(name, slot)| (name.as_str(), slot.aliases())),
            );
            let (slots_map, leaves_map) = std::thread::scope(|scope| {
                let build_leaves = scope.spawn(|| leaves.into_iter().collect::<model::Leaves>());
                let slots_map: Slots = slots.into_iter().collect();
                let leaves_map = build_leaves
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p));
                (slots_map, leaves_map)
            });
            Some(Adopted {
                slots: slots_map,
                unserved,
                leaves: leaves_map,
                index: Arc::new(index),
                fingerprint: scanned.fingerprint,
                complete,
            })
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
