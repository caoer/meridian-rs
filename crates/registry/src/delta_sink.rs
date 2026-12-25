//! The run plane's frame mint (§ A.8 Delta honesty, run-delta ruling
//! 2026-08-14): run applies mint Deltas like every other daemon-side write.
//!
//! The plane's executor commits through its own seam and offers each
//! committed batch's facts to a [`run::executor::DeltaSink`]; this module is
//! the one production implementor. It assembles the frame at the §7.3 single
//! constructor and advances the workspace ring — all inside the executor's
//! write flock, which is what closes the detector window: by the time a
//! detect cycle can take the flock, the ring tip already carries the moved
//! root.
//!
//! The bracket rides the wire door's plane ([`DoorPlane`]) and its two steps:
//! `root_before` is the settled head after the door-entry observation
//! through the workspace's resident memo; `root_after` is
//! the commit's own overlay of the page and receipt bytes onto that memo,
//! and the baseline follows the frame. No corpus is read under the flock; the
//! page is read once more, for a write another process made since the rename.
//!
//! Degradation posture: the mint never fails a landed commit. A post-commit
//! overlay or receipt read failure logs and skips the frame — the detector's
//! next cycle reconciles the change as external (actor-absent), degraded but
//! never wrong — matching the push loop's own log-and-retry posture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use run::executor::{CommitFacts, DeltaSink};
use wire::Root;
use wire_serve::seq::SeqSink as _;

use crate::Registry;
use crate::feed;
use crate::ring::{DoorPlane, WorkspaceRing};

/// The registry's sink: one per served run/script call, bound to the bound
/// workspace's ring. Frames from a multi-commit run chain in commit order
/// because each commit advances the ring before the next can begin.
#[derive(Debug)]
pub(crate) struct RingSink<'a> {
    registry: &'a Registry,
    held: Mutex<Held>,
    /// Eviction-pin guard held from [`DeltaSink::opening`] under
    /// `.meridian/write.lock` through [`DeltaSink::committed`] (or drop).
    pin: Mutex<Option<crate::ring::DoorPin>>,
}

/// The ring and the memo a run's commits go through.
#[derive(Debug, Clone)]
struct Held {
    ring: Arc<WorkspaceRing>,
    /// The workspace memo, borrowed at the first [`DeltaSink::opening`] —
    /// never before: a call that commits nothing never touches the memo.
    /// A commit's overlay goes to the memo its opening observed; re-borrowing
    /// between the two would apply the feed's pending set there.
    cache: Option<Arc<Mutex<fs::DomainCache>>>,
}

impl<'a> RingSink<'a> {
    pub(crate) fn new(registry: &'a Registry, ws: &Path) -> Self {
        RingSink {
            registry,
            held: Mutex::new(Held {
                ring: registry.ring(ws),
                cache: None,
            }),
            pin: Mutex::new(None),
        }
    }

    fn held(&self) -> Held {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn unpin(&self) {
        let _ = self
            .pin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Resolve `(ring, memo)` as one published pair and fill a cold memo
    /// BEFORE `.meridian/write.lock` is taken, so [`DeltaSink::opening`] under
    /// the flock never leads a cold entry or walks the corpus.
    fn prepare_pair(&self, root: &fs::WorkspaceRoot) -> std::io::Result<()> {
        if self.registry.is_stopping() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                fs::caller::Gone::Stopping,
            ));
        }
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = &held.cache
            && self.registry.is_published_pair(&root.0, &held.ring, cache)
            && self
                .registry
                .check_published_cache_root(&root.0, cache)
                .is_ok()
        {
            let cache = Arc::clone(cache);
            drop(held);
            self.registry
                .ensure_memo_filled(&root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                .map_err(|e| {
                    if self.registry.is_stopping() {
                        std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            fs::caller::Gone::Stopping,
                        )
                    } else {
                        e
                    }
                })?;
            return Ok(());
        }
        drop(held);
        let (ring, cache) = self
            .registry
            .door_pair_within(&root.0, Some(crate::registry::DOOR_COOKIE_TIMEOUT), false)
            .map_err(|e| {
                if self.registry.is_stopping() {
                    std::io::Error::new(std::io::ErrorKind::WouldBlock, fs::caller::Gone::Stopping)
                } else {
                    e
                }
            })?;
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.ring = ring;
        held.cache = Some(cache);
        Ok(())
    }

    /// Resolve the workspace's published `(ring, memo)` pair UNDER
    /// `.meridian/write.lock`, without ever leading a cold entry or walking
    /// the corpus.
    fn open_under_flock(
        &self,
        root: &fs::WorkspaceRoot,
    ) -> std::io::Result<crate::registry::DoorPair> {
        if self.registry.is_stopping() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                fs::caller::Gone::Stopping,
            ));
        }
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = &held.cache
<<<<<<< HEAD
            && self.registry.pin_published_pair(&root.0, &held.ring, cache)
=======
            && self.registry.is_published_pair(&root.0, &held.ring, cache)
            && self
                .registry
                .check_published_cache_root(&root.0, cache)
                .is_ok()
>>>>>>> a074c2b7 (fix(registry,docs): reject replaced workspace root in DoorPlane, RingSink, and door_observation_probe)
        {
            *self.pin.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(crate::ring::DoorPin::from_pinned(Arc::clone(&held.ring)));
            return Ok((Arc::clone(&held.ring), Arc::clone(cache)));
        }
        let Some((pin, cache)) = self.registry.published_pair_pinned(&root.0) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "workspace has no published ring/memo pair under write.lock",
            ));
        };
        let ring = Arc::clone(pin.ring());
        *self.pin.lock().unwrap_or_else(PoisonError::into_inner) = Some(pin);
        held.ring = Arc::clone(&ring);
        held.cache = Some(Arc::clone(&cache));
        Ok((ring, cache))
    }
}

/// `root_after` from the commit's own overlay, the write doors' own
/// ([`wire_serve::write::overlay_reserved`]): the page's committed bytes and
/// the receipt's, a domain config first with the rules it states. No walk, no
/// corpus read. Captures commit follow evidence under the same instrumented
/// memo hold (`memo.wait`).
///
/// The bytes landed before this hold began, so another process may have
/// written the same file since, and a borrower may have absorbed that newer
/// leaf and consumed its event: the overlay then puts the commit's older leaf
/// over it. Each member written is therefore read again in the same hold
/// ([`feed::apply`]), after the commit's root is folded: the root and
/// the journal keep the commit's leaf, and the memo ends on the file's.
fn overlay_and_prepare<'a>(
    registry: &Registry,
    root: &fs::WorkspaceRoot,
    plane: &'a DoorPlane<'a>,
    cache: &Arc<Mutex<fs::DomainCache>>,
    facts: &CommitFacts<'_>,
    receipt_after: Option<&model::Document>,
    root_before: &Root,
) -> Result<Option<(Root, wire_serve::seq::Publish<'a>)>, String> {
    let mut written = vec![(facts.page, facts.after.raw.as_str())];
    if let (Some(rp), Some(doc)) = (facts.receipt_path, receipt_after) {
        written.push((rp, doc.raw.as_str()));
    }
    let members = written
        .iter()
        .map(|(rel, _)| PathBuf::from(rel))
        .filter(|rel| feed::member_candidate(rel))
        .collect();
    let mut memo = fs::lock_memo(cache);
    wire_serve::write::overlay_reserved(&mut memo, &written).map_err(|e| format!("{e:?}"))?;
    let folded = memo.chain_root().map_err(|e| e.to_string());
    let rescoped = memo.overlay_rescope().is_some();
    let reread = feed::apply(root, &mut memo, feed::Pending::Paths(members));
    let prepared = folded.map(|folded| {
        let root_after = Root(folded.0);
        if *root_before == root_after && !rescoped {
            None
        } else {
            let publish = plane.prepare_commit_written(&mut memo, &written);
            Some((root_after, publish))
        }
    });
    drop(memo);
    if let feed::Applied::Sweep(cause) = reread
        && let Some(feed) = registry.feed_of(&root.0, cache)
    {
        feed.note_rescan(cause);
    }
    prepared
}

impl DeltaSink for RingSink<'_> {
    fn prepare(&self, root: &fs::WorkspaceRoot) -> std::io::Result<()> {
        self.prepare_pair(root)
    }

    fn opening(
        &self,
        root: &fs::WorkspaceRoot,
        files: &[&str],
    ) -> std::io::Result<model::MerkleRoot> {
        let (ring, cache) = self.open_under_flock(root)?;
        let res = (|| {
            let plane = DoorPlane::published(self.registry, root, &ring, &cache);
            plane.require_published_pair()?;
            let expected_root_id = self
                .registry
                .check_published_cache_root(&root.0, &cache)
                .map_err(|()| {
                    std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace root replaced before commit",
                    )
                })?;
            let mut live = BTreeMap::new();
            for file in files {
                let bytes = match std::fs::read(root.0.join(file)) {
                    Ok(bytes) => Some(bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                live.insert((*file).to_owned(), bytes);
            }
            {
                let mut memo = fs::lock_within(&cache, Some(crate::registry::DOOR_COOKIE_TIMEOUT))?;
                #[cfg(unix)]
                if let Some(expected) = expected_root_id
                    && feed::dir_identity(&root.0).ok() != Some(expected)
                {
                    drop(memo);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace root replaced before commit",
                    ));
                }
                #[cfg(not(unix))]
                let _ = expected_root_id;
                wire_serve::write::take_in_live(root, &mut memo, &live)?;
            }
            let there = live.into_iter();
            plane.overwriting(
                there
                    .filter_map(|(rel, bytes)| Some((rel, bytes?)))
                    .collect(),
            );
            plane.observe()
        })();
        if res.is_err() {
            self.unpin();
        }
        res
    }

    fn aborted(&self, _root: &fs::WorkspaceRoot) {
        self.unpin();
    }

    fn pre_commit(&self, root: &fs::WorkspaceRoot, files: &[(&str, &[u8])]) {
        let Held { ring, .. } = self.held();
        if ring.has_untold() {
            ring.hand_pre_commit(root, files);
        }
    }

    fn committed(&self, root: &fs::WorkspaceRoot, facts: &CommitFacts<'_>) {
        let _pin = self
            .pin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Held {
            ring,
            cache: Some(cache),
        } = &self.held()
        else {
            // `opening` borrowed the memo before any byte landed; a commit
            // without it is an executor ordering defect, never minted around.
            timing::say!("registry: run delta mint: commit offered without an opening");
            return;
        };
        // The receipt file as committed (the flock is still the executor's).
        let receipt_after = match facts.receipt_path {
            Some(rp) => match fs::load(root, Path::new(rp)) {
                Ok(doc) => Some(doc),
                Err(e) => {
                    timing::say!("registry: run delta mint (receipt after tense): {e}");
                    return;
                }
            },
            None => None,
        };
        let root_before = Root(facts.root_before.0.clone());
        let plane = DoorPlane::new(self.registry, root, ring, cache);
        if ring.has_untold_or_debt() {
            let mut pre = vec![(facts.page, facts.before.raw.as_bytes())];
            if let (Some(rp), Some(before)) = (facts.receipt_path, facts.receipt_before) {
                pre.push((rp, before.raw.as_bytes()));
            }
            plane.record_pre_commit_for_debt(&pre);
        }
        let overlay = timing::op::phase("write.overlay");
        let prepared = match overlay_and_prepare(
            self.registry,
            root,
            &plane,
            cache,
            facts,
            receipt_after.as_ref(),
            &root_before,
        ) {
            Ok(Some(prepared)) => {
                overlay.stop();
                prepared
            }
            Ok(None) => {
                overlay.stop();
                return;
            }
            Err(e) => {
                overlay.stop();
                timing::say!("registry: run delta mint (commit overlay): {e}");
                return;
            }
        };
        let (root_after, publish) = prepared;
        let commit = timing::op::phase("write.commit");
        let files = wire_serve::write::commit_delta_files(
            facts.page,
            facts.before,
            facts.after,
            facts
                .receipt_path
                .map(|rp| (rp, facts.receipt_before, receipt_after.as_ref())),
            None, // the run plane mints no pins, so no promotion row
        );
        // Allocate under the executor's flock and record in the same act —
        // no allocation gap exists on this producer. The plane records the
        // frame and moves the baseline onto its `root_after` — no second
        // observation.
        let seq = plane.allocate(&root_before, &root_after, &files);
        let frame = wire_serve::write::assemble_delta(
            seq,
            root_before,
            root_after,
            Some(facts.actor.to_owned()),
            facts.now.map(str::to_owned),
            files,
        );
        publish(&frame);
        commit.stop();
    }

    fn is_stopping(&self) -> bool {
        self.registry.is_stopping()
    }
}

impl run::executor::BirthDoor for RingSink<'_> {
    fn is_stopping(&self) -> bool {
        self.registry.is_stopping()
    }

    fn create(
        &self,
        root: &fs::WorkspaceRoot,
        args: &wire_serve::write::CreateArgs,
    ) -> Result<wire_serve::write::CreateOutcome, Box<wire::ErrorBody>> {
        if self.registry.is_stopping() {
            let mut err = wire::ErrorBody::new(wire::ErrorCode::WorkspaceBusy);
            err.message = Some("the engine is stopping — birth was not committed".to_owned());
            return Err(Box::new(err));
        }
        let (ring, cache) = self
            .registry
            .door_pair_within(&root.0, Some(crate::registry::DOOR_COOKIE_TIMEOUT), true)
            .map_err(|e| wire_serve::write::door_memo_refusal(&e))?;
        let plane = DoorPlane::published(self.registry, root, &ring, &cache);
        let observe = || plane.observe();
        let sql_world = crate::mw_sql::ResidentSql::new(self.registry, &root.0, &cache);
        wire_serve::write::create_with_cache(
            root,
            Some(&plane),
            args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: Some(&sql_world),
                feed: Some(&plane),
            }),
        )
    }
}
