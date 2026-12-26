//! The §6.5 checkpoint's storage site and replay adjudication — the disk half
//! of [`fs::checkpoint`] (merkle-spec §6.5).
//!
//! One file per workspace in its own stable drawer
//! ([`cache::checkpoint_drawer_dir`]) — outside every hash domain by
//! construction, so the object can never move a root or break a held token,
//! and outside the SQL drawer's version segment, so a package release or a SQL
//! schema bump never strands it. Written atomically (temp + rename), read
//! whole, discarded whole.
//!
//! # Lifecycle
//! - **Save** at daemon shutdown, for every workspace holding a resident memo:
//!   that is when the process dies and the in-memory tree with it. An idle-reap
//!   needs no save — the §6.4 feed's registration lifetime already retains the
//!   memo across it.
//! - **Restore** when the registry first creates a workspace's resident memo
//!   ([`crate::Registry::domain_cache`]'s cold entry) — the one door every
//!   consumer already goes through.
//! - **Delete** at `unregister` (the registration ended, and the feed with it)
//!   and on any discard, so one bad file cannot refuse twice.
//!
//! # The cursor, adjudicated here
//! [`fs::checkpoint`] settles LAWFULNESS — may these rows enter as hypotheses —
//! and hands the CURSOR back unjudged. Replay authority is this module's, and
//! trust rides the cursor in neither direction (design ruling § I; §6.3's
//! landed cursor law):
//!
//! - **The cursor anchors** (same epoch, seq inside retained history) ⇒ replay
//!   every frame after it through [`crate::feed::apply`]: exactly the movers
//!   are read and hashed, no unchanged member is touched, no cold rebuild.
//! - **The cursor cannot anchor** ⇒ the **WARM** re-baseline: replay is
//!   forfeited and NOTHING ELSE IS. The rows enter as hypotheses and the §6.2
//!   watermark trust close re-verifies each one before it can serve — the same
//!   instrument that governs a RAM-resident row whose stat evidence is stale.
//!   Re-establishing currency from zero TRUST, never from zero BYTES.
//!
//! A cursor mismatch is CERTAIN across process death — `wire_serve::ring`'s
//! §7.1 law persists no epoch fact — so the warm event fires on every ordinary
//! restart BY DESIGN. That is why it carries its own label and its own receipt
//! field, apart from the cold alarm: reading the cursor as an identity field
//! instead would condemn the object on every restart and it would never once
//! fire. What the restart saves is the cold rebuild (1.45 s measured) and every
//! unchanged member's byte read and re-hash; what it still pays is the §6.2
//! metadata sweep, one `stat` per member and zero bytes (~160 ms, lane B).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::feed;
use crate::ring::WorkspaceRing;

/// The checkpoint filename inside its drawer. The version rides the name as
/// well as the payload's own tag: an old binary meeting a future file never
/// even reads it.
pub(crate) const CHECKPOINT_FILENAME: &str = "checkpoint.v2";

/// What a restore did, published for the card's counters and the daemon log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointReceipt {
    /// Leaf rows adopted from the file.
    pub leaves: usize,
    /// Members re-derived by journal replay (the changed-while-down set).
    pub replayed: u64,
    /// Whether the rows stand without the pre-serve sweep: the stored cursor
    /// anchored against the live journal and the replay ran to its end.
    /// `false` means replay was forfeited: rows adopted as hypotheses, and the §6.2
    /// floor re-verifies every one before anything serves.
    pub anchored: bool,
    /// The label of the WARM re-baseline — replay forfeited, object retained —
    /// or `None` when the replay ran to its end. A COLD re-baseline never reaches a
    /// receipt: the object is gone and the restore answers `None`, which is
    /// what keeps "exactly one loud re-baseline" auditable (the warm event
    /// fires on every process restart BY DESIGN, so it must not share the
    /// cold event's alarm channel).
    pub warm_rebaseline: Option<String>,
    /// Member `stat`s paid by the PRE-SERVE sweep, before this memo was
    /// published (the gate-11 stat floor). Equals the
    /// member count on the unjournaled arm — exactly one sweep over the full
    /// set — and is 0 on the journal-covered arm, where the law demands zero
    /// unchanged members statted.
    pub stats_before_serve: u64,
    /// Member byte reads paid before this memo was published. Each read is
    /// hashed exactly once by construction (`model::leaf_digest` on the bytes
    /// just read), so this is the hash count too. The gate-11 equation:
    /// `reads = hashes = movers + watermark-window re-reads`.
    pub reads_before_serve: u64,
    /// Rows re-read because the §6.2 watermark refused them even though their
    /// `StatKey` matched — the watermark-window term of the equation above,
    /// published because the law requires it (typically zero: it is bounded by
    /// writes landing in the final granularity instant before the save).
    ///
    /// These are the rows this format PRE-SPOILED at save (`fs::checkpoint`'s
    /// smudge), which is how a same-instant same-size in-place write cannot
    /// slip through a stat-match after a restore.
    pub watermark_rereads_before_serve: u64,
}

/// The checkpoint file for `workspace`.
pub(crate) fn path(cache_root: &Path, workspace: &Path) -> PathBuf {
    cache::checkpoint_drawer_dir(cache_root, workspace).join(CHECKPOINT_FILENAME)
}

/// Test helper for the two-stage production save. Production prepares under
/// the memo lock, then commits owned bytes after releasing it.
///
/// The journal cursor is captured by the CALLER before the memo snapshot —
/// under-claiming only re-replays (the overlay is idempotent), over-claiming
/// would skip a change.
#[cfg(test)]
fn save(
    cache_root: &Path,
    workspace: &Path,
    cache: &mut fs::DomainCache,
    journal_instance: String,
    journal_seq: u64,
) -> bool {
    let identity = fs::checkpoint::SaveIdentity {
        workspace: workspace.to_path_buf(),
        journal_instance,
        journal_seq,
    };
    let Some(bytes) = fs::checkpoint::serialize(cache, &identity) else {
        return false; // no observation baseline yet, or an unencodable path
    };
    commit(cache_root, workspace, &bytes)
}

/// Atomically commit already-encoded bytes. No live memo is borrowed here.
/// The drawer is registered first, so listing, clean and GC see it; a drawer
/// another user holds is a skipped save, retried at the next opportunity.
pub(crate) fn commit(cache_root: &Path, workspace: &Path, bytes: &[u8]) -> bool {
    let dir = cache::checkpoint_drawer_dir(cache_root, workspace);
    let Ok(Some(_)) = cache::try_register(&dir, workspace) else {
        return false;
    };
    let written = crate::cache_io::write(&dir, CHECKPOINT_FILENAME, |file| file.write_all(bytes));
    if written.is_ok() {
        let _ = cache::try_stamp_last_use(&dir);
    }
    written.is_ok()
}

/// Read, verify, and replay a workspace's checkpoint. `None` when there is no
/// file, it cannot be read, or it was discarded — in every one of those cases
/// the caller proceeds with a cold memo, which is always correct.
///
/// A discard is LOUD and LABELED, exactly once, and takes the file with it: a
/// checkpoint that cannot be trusted must never be re-offered.
///
/// `ring` is the workspace's LIVE delta ring, or `None` when it holds none —
/// no ring is no journal, so no cursor can anchor and the evidence arm runs.
/// `feed` is the feed-generation cell the restored memo reports into: the
/// one the workspace's watcher was armed with.
pub(crate) fn restore(
    cache_root: &Path,
    workspace: &Path,
    ring: Option<&WorkspaceRing>,
    feed: fs::stable::FeedGen,
) -> Option<(fs::DomainCache, CheckpointReceipt)> {
    let file = path(cache_root, workspace);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) => {
            // The cold fill's own line: with no checkpoint the first
            // observation reads and hashes every member under the memo, and
            // the fleet can only count that event if it is said.
            let why = if e.kind() == std::io::ErrorKind::NotFound {
                "none".to_owned()
            } else {
                format!("unreadable ({e})")
            };
            timing::say!(
                "checkpoint: {why} for {} under {} — cold fill at the first observation",
                workspace.display(),
                file.parent().unwrap_or(&file).display()
            );
            return None;
        }
    };
    let root = fs::WorkspaceRoot(workspace.to_path_buf());
    let scope = match fs::domain::Scope::load(&root) {
        Ok(scope) => scope,
        Err(e) => {
            timing::say!(
                "checkpoint: {} — domain config unreadable ({e}); cold start",
                workspace.display()
            );
            return None;
        }
    };
    let restored = match fs::checkpoint::restore(&bytes, workspace, &scope, feed) {
        Ok(restored) => restored,
        Err(discard) => {
            // COLD re-baseline: the rows are not lawful statements about this
            // world under today's law, so nothing survives. Rare and
            // meaningful — this is the alarm channel, and it stays quiet
            // precisely because the warm event below does not share it.
            timing::say!(
                "checkpoint: COLD RE-BASELINE for {} — {discard}; the checkpoint is discarded \
                     and the corpus rebuilds cold",
                workspace.display()
            );
            let _ = std::fs::remove_file(&file);
            return None;
        }
    };

    let mut cache = restored.cache;
    let leaves = restored.leaves;
    let cursor = wire_serve::ring::Cursor {
        tree_instance: restored.journal_instance,
        seq: restored.journal_seq,
    };
    let receipt = adjudicate(&root, workspace, &file, &mut cache, &cursor, ring, leaves)?;
    barrier(&root, workspace, &file, cache, receipt)
}

/// Adjudicate the CURSOR against the live journal and produce the receipt.
///
/// Anchored ⇒ replay the frames the journal names. Not anchored ⇒ the WARM
/// re-baseline: replay forfeited, rows retained as hypotheses. `None` is the
/// COLD event — the rows cannot be reconciled with disk, so the caller
/// discards the object.
fn adjudicate(
    root: &fs::WorkspaceRoot,
    workspace: &Path,
    file: &Path,
    cache: &mut fs::DomainCache,
    cursor: &wire_serve::ring::Cursor,
    ring: Option<&WorkspaceRing>,
    leaves: usize,
) -> Option<CheckpointReceipt> {
    let anchor = ring.map_or(wire_serve::ring::Anchor::DeadInstance, |ring| {
        ring.can_anchor(cursor)
    });
    let (wire_serve::ring::Anchor::Anchored, Some(ring)) = (anchor, ring) else {
        // WARM re-baseline: the cursor cannot anchor, so REPLAY is forfeited —
        // and nothing else is. The rows enter as hypotheses and the §6.2 floor
        // re-verifies each one before it can serve. Trust never rode the
        // cursor in either direction, so this is not an alarm: it fires on
        // every ordinary process restart by design (§7.1 persists no epoch
        // fact), which is exactly why it is labeled apart from the cold event.
        let label = match anchor {
            wire_serve::ring::Anchor::DeadInstance => {
                "cursor epoch died (restart or reap) — no frame can be replayed"
            }
            _ => "cursor is outside retained history",
        };
        timing::say!(
            "checkpoint: warm re-baseline for {} — {label}; {leaves} leaf row(s) adopted as \
             hypotheses, each re-verified against disk by the §6.2 trust close before it serves",
            workspace.display()
        );
        return Some(CheckpointReceipt {
            leaves,
            replayed: 0,
            anchored: false,
            warm_rebaseline: Some(label.to_owned()),
            stats_before_serve: 0,
            reads_before_serve: 0,
            watermark_rereads_before_serve: 0,
        });
    };
    // The cursor anchors: replay exactly the members the journal names. One
    // read and one hash per changed member, zero unchanged members statted,
    // no cold rebuild.
    let paths = replay_paths(ring, cursor.seq);
    match feed::apply(root, cache, paths) {
        feed::Applied::Members(replayed) => Some(CheckpointReceipt {
            leaves,
            replayed,
            anchored: true,
            warm_rebaseline: None,
            stats_before_serve: 0,
            reads_before_serve: replayed,
            watermark_rereads_before_serve: 0,
        }),
        feed::Applied::Sweep(feed::RescanCause::UnreadableMember) => {
            // A member the journal NAMED could not be derived, and absence
            // would be a lie. The rows can no longer be reconciled with disk,
            // so this is the COLD event.
            timing::say!(
                "checkpoint: COLD RE-BASELINE for {} — replay could not derive a named member; \
                 the checkpoint is discarded and the workspace starts cold",
                workspace.display()
            );
            let _ = std::fs::remove_file(file);
            None
        }
        // Nothing is replayed when a journal frame names less than moved (a
        // `rescope`, an `overflow`), or names a domain config whose bytes
        // differ from the checkpoint's leaf: the rows are the old config's,
        // the scope is the new one's. They stay hypotheses, and the pre-serve
        // sweep brings both to the disk.
        feed::Applied::Requeued(_) | feed::Applied::DeferredForSweep => Some(CheckpointReceipt {
            leaves,
            replayed: 0,
            anchored: false,
            warm_rebaseline: Some("requeued concurrent overlay".to_owned()),
            stats_before_serve: 0,
            reads_before_serve: 0,
            watermark_rereads_before_serve: 0,
        }),
        feed::Applied::Sweep(cause) | feed::Applied::Rebaselined(cause) => {
            timing::say!(
                "checkpoint: warm re-baseline for {} — the rescan ladder ({}) ended the replay; \
                 no replay is claimed and the pre-serve sweep covers every member",
                workspace.display(),
                cause.name()
            );
            Some(CheckpointReceipt {
                leaves,
                replayed: 0,
                anchored: false,
                warm_rebaseline: Some(format!("rescan ladder took over: {}", cause.name())),
                stats_before_serve: 0,
                reads_before_serve: 0,
                watermark_rereads_before_serve: 0,
            })
        }
    }
}

/// **The pre-serve barrier** (the gate-11 stat floor).
///
/// Restored rows are HYPOTHESES, never state. Across an unjournaled gap — any
/// process death today, since §7.1 persists no epoch fact — no restored row
/// may serve, and no answer may be derived from one, until exactly one
/// §6.2-governed metadata sweep has completed over the FULL member set: one
/// `stat` per member, zero bytes for anything that did not move.
///
/// It runs HERE, inside the restore, which is what makes the barrier
/// structural rather than disciplinary: an unswept memo never leaves this
/// module, so no caller can publish one, borrow one, or answer from one. Lazy,
/// deferred, or post-first-serve verification is refused BY CONSTRUCTION —
/// there is no code path that hands back rows the sweep has not covered.
///
/// On the journal-covered arm the sweep does NOT run: the law demands zero
/// unchanged members statted there, and the replay already reconciled every
/// member the journal named.
///
/// A sweep that fails is the COLD event — the rows cannot be reconciled with
/// disk, so the object is discarded and the corpus rebuilds.
fn barrier(
    root: &fs::WorkspaceRoot,
    workspace: &Path,
    file: &Path,
    mut cache: fs::DomainCache,
    mut receipt: CheckpointReceipt,
) -> Option<(fs::DomainCache, CheckpointReceipt)> {
    if receipt.anchored {
        return Some((cache, receipt));
    }
    if let Err(e) = cache.root(root) {
        timing::say!(
            "checkpoint: COLD RE-BASELINE for {} — the pre-serve sweep failed ({e}); the \
             restored rows can never serve, so the checkpoint is discarded and the corpus \
             rebuilds cold",
            workspace.display()
        );
        let _ = std::fs::remove_file(file);
        return None;
    }
    receipt.stats_before_serve = cache.member_stats();
    receipt.reads_before_serve = cache.leaves_read();
    receipt.watermark_rereads_before_serve = cache.watermark_rereads();
    timing::say!(
        "checkpoint: pre-serve sweep complete for {} — {} member stat(s), {} read+hash \
         ({} of them watermark-window re-reads); every other row cost zero bytes, and the \
         rows may now serve",
        workspace.display(),
        receipt.stats_before_serve,
        receipt.reads_before_serve,
        receipt.watermark_rereads_before_serve
    );
    Some((cache, receipt))
}

/// Delete a workspace's checkpoint — the registration ended, so its derived
/// index must not outlive it.
pub(crate) fn discard(cache_root: &Path, workspace: &Path) {
    let _ = std::fs::remove_file(path(cache_root, workspace));
}

/// Every member path the journal names after `seq`, as a feed take. A rename
/// carries BOTH halves (the origin path leaves the fold, the destination
/// enters it), so neither side is missed.
///
/// A frame with a `rescope` or an `overflow` names less than moved
/// (wire-contract § A.9): its files are no replay, and the take is a sweep. So
/// does a ring that holds a change it has not told.
fn replay_paths(ring: &WorkspaceRing, seq: u64) -> feed::Pending {
    if ring.has_untold() {
        return feed::Pending::All(feed::RescanCause::MissedEvent);
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for frame in ring.frames_after(seq) {
        if frame.rescope.is_some() || frame.overflow.is_some() {
            return feed::Pending::All(feed::RescanCause::MissedEvent);
        }
        for file in &frame.delta.files {
            paths.push(PathBuf::from(file.path.0.clone()));
            if let Some(from) = &file.from_path {
                paths.push(PathBuf::from(from.0.clone()));
            }
        }
    }
    if paths.is_empty() {
        return feed::Pending::Clean;
    }
    paths.sort();
    paths.dedup();
    feed::Pending::Paths(paths)
}

#[cfg(test)]
mod tests {
    //! The §6.5 checkpoint gates, counters published on every assertion.

    use super::*;
    use crate::Registry;
    use crate::state::StateStore;

    /// `home/ws` seeded with three members, and `home/cache` beside it (so
    /// the corpus walk never sees the drawer).
    fn workspace(home: &Path) -> (PathBuf, PathBuf) {
        let ws = home.join("ws");
        let cache_root = home.join("cache");
        std::fs::create_dir_all(ws.join("notes")).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        std::fs::write(ws.join("notes/b.md"), "# B\n").unwrap();
        std::fs::write(ws.join("notes/c.md"), "# C\n").unwrap();
        (ws, cache_root)
    }

    /// An observed memo over `ws` — the state a live daemon holds.
    fn observed(ws: &Path) -> fs::DomainCache {
        let mut cache = fs::DomainCache::new();
        cache.root(&fs::WorkspaceRoot(ws.to_path_buf())).unwrap();
        cache
    }

    /// A frame at `seq` naming `rel` as modified — one journaled change.
    fn frame(seq: u64, rel: &str) -> wire::DeltaFrame {
        wire::DeltaFrame {
            delta: wire::Delta {
                seq,
                root_before: wire::Root(format!("b3:{:064x}", seq - 1)),
                root_after: wire::Root(format!("b3:{seq:064x}")),
                actor: None,
                now: None,
                files: vec![wire::DeltaFile {
                    path: wire::Path(rel.to_owned()),
                    change: wire::FileChange::Modified,
                    from_path: None,
                    file_rev_before: None,
                    file_rev_after: None,
                    nodes: vec![],
                }],
            },
            effects: vec![],
            rescope: None,
            overflow: None,
            replicated: false,
        }
    }

    /// **Codex gate 11**, the anchored arm: one journaled change while down
    /// costs exactly one file read and hashed, zero unchanged members
    /// statted, and no cold rebuild. Every clause is asserted through a
    /// published counter, not an impression.
    #[test]
    fn gate_11_one_journaled_change_costs_one_read_zero_stats_no_cold_rebuild() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());

        // A live daemon: resident memo, live journal, checkpoint at shutdown.
        let mut memo = observed(&ws);
        let ring = WorkspaceRing::new(&root);
        assert!(save(
            &cache_root,
            &ws,
            &mut memo,
            ring.instance(),
            ring.seq()
        ));

        // Down: exactly one member changes, and the journal records it.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(ws.join("notes/b.md"), "# B moved\n").unwrap();
        ring.advance(frame(1, "notes/b.md"));

        // Restart: restore and replay.
        let (mut back, receipt) = restore(
            &cache_root,
            &ws,
            Some(&ring),
            fs::stable::FeedGen::default(),
        )
        .expect("the checkpoint restores");

        assert!(
            receipt.anchored,
            "the cursor anchors against its own journal"
        );
        assert_eq!(receipt.leaves, 3, "every leaf row is adopted");
        assert_eq!(
            receipt.replayed, 1,
            "gate 11: exactly one file read and hashed — the one journaled change"
        );
        assert_eq!(
            back.listings(),
            0,
            "gate 11: zero unchanged members statted — no directory was ever enumerated"
        );
        assert_eq!(
            back.leaves_read(),
            0,
            "gate 11: no cold rebuild — the observation path read no member's bytes"
        );
        // And the replayed state is CORRECT: the restored root equals a fresh
        // derivation of the same disk.
        assert_eq!(
            back.overlay_root().unwrap(),
            fs::DomainCache::new().root(&root).unwrap(),
            "the replayed tree equals a full re-derivation"
        );
    }

    /// A journaled config edit ends the replay before any path is applied, so
    /// the restored rows are the old config's: the pre-serve sweep runs, and
    /// the memo that leaves the restore holds the disk's own root.
    #[test]
    fn a_journaled_config_edit_is_swept_before_the_memo_serves() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());
        let mut memo = observed(&ws);
        let ring = WorkspaceRing::new(&root);
        let (instance, seq) = (ring.instance(), ring.seq());
        assert!(save(&cache_root, &ws, &mut memo, instance, seq));

        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        let config = fs::domain::DOMAIN_CONFIG_PATH;
        std::fs::write(ws.join(config), "---\nignore:\n  - \"notes/**\"\n---\n").unwrap();
        ring.advance(frame(1, config));

        let feed = fs::stable::FeedGen::default();
        let (mut back, receipt) = restore(&cache_root, &ws, Some(&ring), feed).unwrap();
        assert!(!receipt.anchored, "{receipt:?}");
        assert_eq!(receipt.stats_before_serve, 2, "one stat per member");
        assert_eq!(
            back.overlay_root().unwrap(),
            fs::DomainCache::new().root(&root).unwrap(),
            "a write door's chain head is the disk's root"
        );
    }

    /// A frame with a `rescope` or an `overflow` names less than moved
    /// (wire-contract § A.9): its replay is a sweep, and the restored root is
    /// the disk's.
    #[test]
    fn a_frame_that_names_less_than_moved_is_swept_not_replayed() {
        let mut rescoped = frame(1, "a.md");
        rescoped.rescope = Some(wire::Rescope {
            cause: wire::Path(fs::domain::CONFIG_FILE_NAME.to_owned()),
            unattested: 0,
            attested: 1,
        });
        let mut overflowed = frame(1, "a.md");
        overflowed.overflow = Some(wire::Overflow { dropped: 1 });
        for journaled in [rescoped, overflowed] {
            let home = tempfile::tempdir().unwrap();
            let (ws, cache_root) = workspace(home.path());
            let root = fs::WorkspaceRoot(ws.clone());
            let mut memo = observed(&ws);
            let ring = WorkspaceRing::new(&root);
            let (instance, seq) = (ring.instance(), ring.seq());
            assert!(save(&cache_root, &ws, &mut memo, instance, seq));
            std::fs::write(ws.join("a.md"), "# A moved\n").unwrap();
            std::fs::write(ws.join("unnamed.md"), "# Counted, not named\n").unwrap();
            ring.advance(journaled);
            let feed = fs::stable::FeedGen::default();
            let (mut back, receipt) = restore(&cache_root, &ws, Some(&ring), feed).unwrap();
            assert!(!receipt.anchored, "{receipt:?}");
            assert_eq!(
                back.overlay_root().unwrap(),
                fs::domain_snapshot(&root).unwrap().1
            );
        }
    }

    /// A journaled path that cannot be read starts the workspace cold: no
    /// receipt, and the checkpoint is gone.
    #[test]
    fn an_unreadable_journaled_path_discards_the_checkpoint() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let mut memo = observed(&ws);
        let ring = WorkspaceRing::new(&fs::WorkspaceRoot(ws.clone()));
        let (instance, seq) = (ring.instance(), ring.seq());
        assert!(save(&cache_root, &ws, &mut memo, instance, seq));
        std::fs::create_dir(ws.join("ghost.md")).unwrap();
        ring.advance(frame(1, "ghost.md"));
        for attempt in ["the replay", "the discarded file"] {
            let feed = fs::stable::FeedGen::default();
            assert!(
                restore(&cache_root, &ws, Some(&ring), feed).is_none(),
                "{attempt} restores nothing"
            );
            std::fs::remove_dir(ws.join("ghost.md")).ok();
        }
    }

    /// **Gate 11, unjournaled arm** — the stat floor's behavioral acceptance
    /// gate, encoded.
    ///
    /// Across a gap no journal covers (any process death today), restored rows
    /// serve ONLY after the pre-serve §6.2 sweep completes. Counters published
    /// and gated: `stats = member count`, exactly once, ALL BEFORE FIRST
    /// SERVE; `reads = hashes = movers`; zero unchanged members read or
    /// hashed.
    ///
    /// **This test fails a lazy implementation, not merely an incorrect one.**
    /// The counters are read from the receipt the restore hands back — the
    /// same instant the memo first becomes reachable — so a build that
    /// deferred the sweep to the first serve, or ran it in the background,
    /// reports `stats_before_serve == 0` here and fails, even though its
    /// eventual answers would be identical.
    #[test]
    fn gate_11_unjournaled_gap_sweeps_before_any_row_serves() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());

        let mut memo = observed(&ws);
        let dead = WorkspaceRing::new(&root);
        assert!(save(
            &cache_root,
            &ws,
            &mut memo,
            dead.instance(),
            dead.seq()
        ));

        // The gap no journal covers: the process dies, one member moves, and
        // the new epoch's ring cannot anchor the stored cursor.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(ws.join("notes/b.md"), "# B moved while down\n").unwrap();
        let restarted = WorkspaceRing::new(&root);

        let (mut back, receipt) = restore(
            &cache_root,
            &ws,
            Some(&restarted),
            fs::stable::FeedGen::default(),
        )
        .expect("rows survive an unjournaled gap");

        // One labeled warm re-baseline on cursor no-anchor, object retained.
        assert!(!receipt.anchored);
        assert!(
            receipt.warm_rebaseline.is_some(),
            "the warm event is labeled"
        );
        assert_eq!(receipt.leaves, 3, "the object is retained, whole");

        // stats = member count, exactly once, all before first serve.
        assert_eq!(
            receipt.stats_before_serve, 3,
            "one stat per member, and the sweep completed BEFORE this memo was reachable"
        );
        // reads = hashes = movers + watermark-window re-reads (Repair 2).
        // Each read is hashed exactly once by construction, so one counter
        // gates both. The EQUATION is asserted rather than a bare number
        // because the re-read term is real, not hypothetical: a row written in
        // the final granularity instant before the save is pre-spoiled by the
        // smudge and re-read here, and a coarse backend makes that reachable.
        assert_eq!(
            receipt.reads_before_serve,
            1 + receipt.watermark_rereads_before_serve,
            "exactly one mover, plus whatever the watermark window forced — and nothing else"
        );

        // No cold rebuild: the sweep re-derived nothing it did not have to,
        // and the answer is the disk's truth.
        assert_eq!(
            back.root(&root).unwrap(),
            fs::DomainCache::new().root(&root).unwrap()
        );
        // Gate 10 is untouched because the sweep IS the new epoch's baseline
        // event: having completed it, the memo vouches for its own currency,
        // which is the precondition the quiet path stands on. (Gate 10's own
        // quiet-window assertions belong to the rescan-ladder card; what this
        // card owes is that a restored memo reaches that state at all, rather
        // than sitting untrusted and forcing a sweep on every later question.)
        assert_eq!(back.guard_currency(), fs::stable::GuardCurrency::Trusted);
    }

    /// **The anti-vacuity gate** (design ruling § I): a cursor mismatch ALONE
    /// must not discard the object. Read as an identity field the cursor would
    /// condemn the checkpoint on every ordinary restart — §7.1 persists no
    /// epoch fact, so the mismatch is CERTAIN — and the object would never
    /// once fire. Restore across that restart must reach the memo with its
    /// rows intact, the file still on disk, and zero unchanged members read.
    #[test]
    fn a_cursor_mismatch_alone_never_discards_the_object() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());

        let mut memo = observed(&ws);
        let dead = WorkspaceRing::new(&root);
        assert!(save(
            &cache_root,
            &ws,
            &mut memo,
            dead.instance(),
            dead.seq()
        ));

        // The ordinary restart: a new epoch, so the stored cursor is certain
        // to mismatch.
        let restarted = WorkspaceRing::new(&root);
        assert_ne!(dead.instance(), restarted.instance());

        let (back, receipt) = restore(
            &cache_root,
            &ws,
            Some(&restarted),
            fs::stable::FeedGen::default(),
        )
        .expect("a cursor mismatch forfeits replay, never the object");

        assert_eq!(receipt.leaves, 3, "every row survives the warm re-baseline");
        assert!(receipt.warm_rebaseline.is_some(), "and it is labeled warm");
        assert_eq!(
            back.leaves_read(),
            0,
            "zero unchanged members read — the whole point of keeping the rows"
        );
        assert!(
            path(&cache_root, &ws).exists(),
            "the file survives too: only a COLD re-baseline removes it"
        );
    }

    /// The warm arm end to end: rows adopted as hypotheses, and the §6.2 floor
    /// re-verifies every one — the changed member is re-read, the unchanged
    /// ones are not, and the answer is the disk's truth.
    #[test]
    fn a_dead_cursor_keeps_the_rows_as_evidence_and_re_baselines_once() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());

        let mut memo = observed(&ws);
        let dead = WorkspaceRing::new(&root);
        assert!(save(
            &cache_root,
            &ws,
            &mut memo,
            dead.instance(),
            dead.seq()
        ));

        // A restart mints a NEW ring: the stored numbering is gone.
        let fresh = WorkspaceRing::new(&root);
        assert_ne!(dead.instance(), fresh.instance());
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(ws.join("notes/b.md"), "# B moved while down\n").unwrap();

        let (mut back, receipt) = restore(
            &cache_root,
            &ws,
            Some(&fresh),
            fs::stable::FeedGen::default(),
        )
        .expect("rows survive a dead cursor");
        assert!(!receipt.anchored);
        assert_eq!(receipt.replayed, 0, "nothing can be replayed");
        assert_eq!(receipt.leaves, 3, "the rows are adopted as evidence");
        assert!(
            receipt
                .warm_rebaseline
                .as_deref()
                .is_some_and(|label| label.contains("cursor epoch died")),
            "the warm re-baseline is labeled, not silent"
        );

        // The floor that makes the evidence arm sound: a live observation
        // re-verifies every member, so the answer is the truth on disk — the
        // changed member is re-read, the unchanged ones are not.
        assert_eq!(
            back.root(&root).unwrap(),
            fs::DomainCache::new().root(&root).unwrap(),
            "the observation answers the disk's truth, never the stored rows"
        );
        assert_eq!(
            back.leaves_read(),
            1,
            "only the member that moved was re-read — cost follows change"
        );
    }

    /// A checkpoint can never outlive a `domain_version` change: the restore
    /// discards loudly and TAKES THE FILE WITH IT, so one bad file cannot
    /// refuse twice.
    #[test]
    fn a_domain_version_bump_discards_and_deletes_the_file() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let root = fs::WorkspaceRoot(ws.clone());
        let mut memo = observed(&ws);
        let ring = WorkspaceRing::new(&root);
        assert!(save(
            &cache_root,
            &ws,
            &mut memo,
            ring.instance(),
            ring.seq()
        ));
        assert!(path(&cache_root, &ws).exists());

        // The hash law's other dimension moves.
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(ws.join("meridian/domain.md"), "---\nversion: 3\n---\n").unwrap();

        assert!(
            restore(
                &cache_root,
                &ws,
                Some(&ring),
                fs::stable::FeedGen::default()
            )
            .is_none(),
            "a checkpoint may not outlive the domain version it was folded under"
        );
        assert!(
            !path(&cache_root, &ws).exists(),
            "the discarded file is removed — it must never be re-offered"
        );
    }

    /// The registry's own wiring: a cold `domain_cache` adopts the file and
    /// publishes its receipt; `unregister` ends the registration and the
    /// derived index with it.
    #[test]
    fn the_registry_adopts_at_cold_entry_and_discards_at_unregister() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let ws = std::fs::canonicalize(&ws).unwrap();

        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root.clone(),
            Vec::new(),
        );
        // Production registers the workspace before warming its memo.
        reg.register(&ws);
        // Warm it: the memo observes, then the shutdown hook persists it.
        reg.domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&fs::WorkspaceRoot(ws.clone()))
            .unwrap();
        reg.save_checkpoints();
        assert!(path(&cache_root, &ws).exists(), "shutdown persisted it");

        // A fresh registry over the same drawer — the restart.
        let restarted = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root.clone(),
            Vec::new(),
        );
        restarted.register(&ws);
        assert!(
            restarted.checkpoint_receipt(&ws).is_none(),
            "no receipt before the first borrow"
        );
        let _ = restarted.domain_cache(&ws);
        let receipt = restarted
            .checkpoint_receipt(&ws)
            .expect("the cold entry adopted the checkpoint");
        assert_eq!(receipt.leaves, 3);

        restarted.unregister(&ws);
        assert!(
            !path(&cache_root, &ws).exists(),
            "the derived index does not outlive its registration"
        );
    }

    /// The first warm pass after a restart walks no more than the cold entry
    /// alone: the pass's currency check finds the feed that entry armed and
    /// vouches over the restored memo, never flooring as `no_feed` into a
    /// second full sweep. Two restarts over one checkpoint: one only enters,
    /// one warms; their memos must have swept the same number of times.
    #[test]
    fn the_first_warm_after_a_restart_sweeps_no_more_than_the_cold_entry() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let ws = std::fs::canonicalize(&ws).unwrap();
        let state = || StateStore::new(home.path().join("state.json"));

        let reg = Registry::new(state(), cache_root.clone(), Vec::new());
        reg.register(&ws);
        reg.domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&fs::WorkspaceRoot(ws.clone()))
            .unwrap();
        reg.save_checkpoints();
        drop(reg);

        let sweeps = |reg: &Registry| reg.domain_cache(&ws).lock().unwrap().sweeps();
        let entered = Registry::new(state(), cache_root.clone(), Vec::new());
        entered.register(&ws);
        let entry_only = sweeps(&entered);
        assert!(
            entered.checkpoint_receipt(&ws).is_some(),
            "the cold entry adopted the checkpoint"
        );
        drop(entered);

        let warmed = Registry::new(state(), cache_root.clone(), Vec::new());
        warmed.register(&ws);
        warmed.warm_or_build(&ws).unwrap();
        assert!(warmed.checkpoint_receipt(&ws).is_some());
        assert_eq!(
            sweeps(&warmed),
            entry_only,
            "the first warm adds no sweep to the cold entry's"
        );
    }

    /// A SQL salt or package bump moves the version segment: the next start
    /// looks in a fresh SQL drawer and the old one is unreachable. The
    /// checkpoint lives outside that segment, so the restart is WARM — the
    /// rows adopted and re-verified by stat — never the cold fill. Removing
    /// the whole SQL drawer is what a segment move looks like to the new
    /// binary.
    #[test]
    fn a_version_segment_move_restarts_warm() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let ws = std::fs::canonicalize(&ws).unwrap();
        let state = || StateStore::new(home.path().join("state.json"));

        let reg = Registry::new(state(), cache_root.clone(), Vec::new());
        reg.register(&ws);
        reg.domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&fs::WorkspaceRoot(ws.clone()))
            .unwrap();
        reg.save_checkpoints();
        assert!(path(&cache_root, &ws).exists(), "shutdown persisted it");
        assert!(
            matches!(
                cache::probe(&cache::checkpoint_drawer_dir(&cache_root, &ws)),
                cache::Probe::Hit(_)
            ),
            "the checkpoint drawer is registered, so listing, clean and GC see it"
        );

        let sql_drawer = cache::drawer_dir(&cache_root, &ws);
        if sql_drawer.exists() {
            std::fs::remove_dir_all(&sql_drawer).unwrap();
        }

        let restarted = Registry::new(state(), cache_root.clone(), Vec::new());
        restarted.register(&ws);
        let _ = restarted.domain_cache(&ws);
        let receipt = restarted
            .checkpoint_receipt(&ws)
            .expect("the checkpoint outlives the SQL drawer's segment");
        assert_eq!(receipt.leaves, 3);
        assert!(
            receipt.warm_rebaseline.is_some(),
            "a restart across the move is the warm re-baseline"
        );
        assert_eq!(
            receipt.reads_before_serve, receipt.watermark_rereads_before_serve,
            "no member that did not move was read — not the cold fill"
        );
    }

    /// A caller that leaves while its request restores the checkpoint costs
    /// nobody the checkpoint.
    #[test]
    fn a_caller_that_leaves_during_the_restore_leaves_the_checkpoint() {
        let home = tempfile::tempdir().unwrap();
        let (ws, cache_root) = workspace(home.path());
        let ws = std::fs::canonicalize(&ws).unwrap();
        let state = || StateStore::new(home.path().join("state.json"));
        let reg = Registry::new(state(), cache_root.clone(), Vec::new());
        reg.register(&ws);
        reg.domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&fs::WorkspaceRoot(ws.clone()))
            .unwrap();
        reg.save_checkpoints();
        drop(reg);
        assert!(path(&cache_root, &ws).exists());

        let restarted = Registry::new(state(), cache_root.clone(), Vec::new());
        restarted.register(&ws);
        {
            let _watch = fs::caller::watch(|| Some(fs::caller::Gone::Left));
            let _ = restarted.domain_cache_for_caller(&ws);
        }
        assert!(
            path(&cache_root, &ws).exists(),
            "a departure is no evidence against the rows"
        );
        let _ = restarted.domain_cache(&ws); // the next caller
        assert!(
            restarted.checkpoint_receipt(&ws).is_some(),
            "the next caller still starts warm"
        );
    }
}
