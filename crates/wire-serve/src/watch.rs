//! External-change classifier, shared by the serving host.
//! `WatchState` tracks the world at the root last told; each reconcile is
//! two-way:
//!
//! - snapshot root == watch root → nothing;
//! - else → external: one change set = one root advance = one Delta;
//!   `actor`/`now` absent (§7.1); `seq` at detection; one production constructor.
//!
//! **Rename ruling (sharpened by § A.9):** within one batch, exactly one
//! DISK-TRUE removal (the path is gone from disk) + exactly one added path
//! with byte-equal content, and no re-scope cause → `renamed` + `from_path`.
//! Else delete+create, `from_path` unwired — a still-on-disk origin is a
//! membership leave and never pairs.
//!
//! **§ A.9 re-scope honesty:** a removed path still present on disk mints
//! `unattested` (it left the ATTESTED SET), never `deleted`. When the
//! effective domain config changed between baselines, membership-only
//! changes collapse into the frame's `rescope` summary (cause + counts) and
//! the cause row rides first; the enumeration is bounded at
//! [`MAX_DELTA_FILES`] with an `overflow` count past it. A write door's own
//! frame carries its re-scope ([`door_rescope`]); the files its rules admit
//! are told by a later frame, which counts them as `attested`
//! ([`WatchState`]'s `unread`).
//!
//! **§52 per-file degradation** (node-rev-merkle-spec §3, line 52): a non-UTF-8
//! member's bytes already moved the root (`domain_snapshot` folds raw bytes),
//! so the delta names it — but it serves no spans/nodes, so its entry carries
//! no revs and no node entries, and it feeds no reaction. Siblings in the same
//! change set are served in full. One poison member never refuses the frame:
//! a refused reconcile would starve the subscription on every detect cycle
//! until the file is removed — the corpus-plane incident's watch-leg twin
//! (`fs::build_corpus`'s unserved slot is the corpus twin of the degraded
//! entry).
//!
//! **The watch root is the root last told.** Every change is a [`Step`] from
//! the watch root, and taking a step moves the watch root whether or not its
//! bodies are read or its frame is minted. So "nothing to tell" is one
//! question, the corpus against the root a subscriber was last told, and every
//! frame starts where the one before it ended. A write door tells a small
//! outside change ahead of its commit ([`stage`], [`publish`]) and numbers a
//! large one ([`reserve`]) for the detector to mint off the lock
//! ([`Late`], [`fill`]). The recorded commit then moves the watch root
//! onto its `root_after` ([`WatchState::follow`]).
//!
//! **Bodies can lag, leaves cannot.** A path whose retained body is not the
//! one at the watch root is named with its leaf ([`WatchState::heap_bytes`]
//! counts them), and the next observation is compared with that leaf. A frame
//! minted late serves a file whose bytes are gone from disk without its rev
//! and nodes: a later frame tells what replaced them.
//!
//! Shared here: the three-way disposition, the rename ruling, the wire
//! projection. Host driver: the registry, on its subscription detection cycle.

use std::collections::{BTreeMap, BTreeSet};

use wire::{DeltaFile, DeltaFrame, ErrorBody, FileChange, NodeRev, Overflow, Path, Rescope, Root};

use crate::ring::RootRing;

/// § A.9: the file-enumeration bound one frame may carry. Sized so that a
/// sweep merge into a corpus root is named whole: on devstation-nyc-1 the
/// merges of a day changed 132 files at the median and 637 at most, and a
/// listed row is about 270 bytes of JSON, so a full frame is about 280 kB. An
/// overflow costs every consumer a full pass. What one consumer shows of a
/// frame is its own bound. Rows past the bound (deterministic order: cause
/// first, then path-sorted) drop into `overflow.dropped`.
pub const MAX_DELTA_FILES: usize = 1024;

/// The world at the ring tip: the watcher's baseline + its folded root +
/// the effective scope the baseline was taken under (§ A.9 re-scope
/// detection compares scopes semantically, never bytes).
/// Unprimed until the first successful snapshot — the epoch's baseline.
#[derive(Debug)]
pub struct WatchState {
    watcher: fs::Watcher,
    root: Option<Root>,
    scope: Option<fs::domain::Scope>,
    /// The scopes a step replaced since the last full observation the
    /// baseline took in. A door's rules can admit files its commit did not
    /// read: an added path one of these excludes entered the set, it was not
    /// born (§ A.9).
    unread: Vec<fs::domain::Scope>,
    /// Re-scopes so far ([`WatchState::rescopes`]).
    rescopes: u64,
    /// Members whose retained body is not the one at `root`, each with its
    /// leaf there.
    behind: BTreeMap<String, [u8; 32]>,
    /// Monotonic counter stamping every retained body installation or removal
    /// so rebase and commit provenance decide by version rather than digest
    /// equality (R1 row 3, R9 rows 5 & 12).
    next_ver: u64,
    /// Version stamped on the whole baseline at the last full `replace`
    /// (`prime` / initial `reconcile`); paths absent from `body_ver` inherit
    /// this version without per-file map overhead.
    base_ver: u64,
    /// Per-path version for every member whose body moved or was removed since
    /// `base_ver`.
    body_ver: BTreeMap<String, u64>,
    /// Paths whose numbered outside change was told without reaching the armed
    /// hooks (R1 rows 1 & 2): each holds the oldest unfed `before` body until
    /// settled by the next step, commit, or lagging read of that path.
    ///
    /// Invariant (PR #692 R1): an entry lives in `debt` only while `behind`
    /// stands at that outside change's leaf; `move_onto` infallibly clears any
    /// entry whose path leaves `behind` or moves to a different leaf.
    debt: BTreeMap<String, fs::PreparedBaseline>,
    /// Monotonic counter bumped on every mutation to `debt` so off-lock staged
    /// steps detect debt settlement/insertion even when `root` is unchanged.
    debt_epoch: u64,
}

/// Superseded bodies a transition released. Drop it with no lock held: the
/// last handle on a retained body can unlink its backing.
#[derive(Debug, Default)]
#[must_use]
pub struct Retired(Vec<fs::PreparedBaseline>);

/// One path of a [`Step`]: its leaf on both sides, `None` for no member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Moved {
    before: Option<[u8; 32]>,
    after: Option<[u8; 32]>,
}

/// One change of the corpus from the watch root to an observed root, with all
/// its frame needs but the new bytes.
#[derive(Debug, Clone)]
pub struct Step {
    root_before: Root,
    root_after: Root,
    scope_before: Option<fs::domain::Scope>,
    scope: fs::domain::Scope,
    unread: Vec<fs::domain::Scope>,
    rescopes: u64,
    moved: BTreeMap<String, Moved>,
    /// The bodies at `root_before`, as the baseline held them.
    held: fs::PreparedBaseline,
    /// The `WatchState` body version each moved path's `held` entry came from.
    held_ver: BTreeMap<String, u64>,
    /// The `WatchState::debt_epoch` when this step was built/refreshed.
    debt_epoch: u64,
    retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
}

impl Step {
    /// Does this step expect `digest` as the `after` leaf of `path`?
    #[must_use]
    pub fn wants_after(&self, path: &str, digest: [u8; 32]) -> bool {
        self.moved
            .get(path)
            .is_some_and(|moved| moved.after == Some(digest))
    }

    /// The root the change ends at.
    #[must_use]
    pub fn root_after(&self) -> &Root {
        &self.root_after
    }

    /// The scope `root_after` folds under.
    #[must_use]
    pub fn scope(&self) -> &fs::domain::Scope {
        &self.scope
    }

    /// Does this step move `path`?
    #[must_use]
    pub fn moves_path(&self, path: &str) -> bool {
        self.moved.contains_key(path)
    }

    /// Every path moved by this step.
    pub fn moved_paths(&self) -> impl Iterator<Item = &str> {
        self.moved.keys().map(String::as_str)
    }

    /// Of `bytes`, those of files this step ended at.
    #[must_use]
    pub fn own_bytes(&self, bytes: &Bodies) -> Bodies {
        let own = bytes.iter().filter(|(path, bytes)| {
            let after = self.moved.get(*path).and_then(|moved| moved.after);
            after.is_some_and(|leaf| leaf == model::leaf_digest(bytes))
        });
        own.map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect()
    }

    /// Does `watch` still stand where this step starts?
    #[must_use]
    pub fn starts_at(&self, watch: &WatchState) -> bool {
        watch.root.as_ref() == Some(&self.root_before) && watch.rescopes == self.rescopes
    }

    /// Does `watch` still stand where this step started with unchanged debt
    /// and unchanged held body versions for every moved path (PR #657 R2 P1 #5)?
    #[must_use]
    pub fn still_matches(&self, watch: &WatchState) -> bool {
        self.starts_at(watch)
            && self.debt_epoch == watch.debt_epoch
            && self
                .held_ver
                .iter()
                .all(|(path, &ver)| watch.entry_ver(path) == ver)
    }

    /// Is `other` the same change?
    #[must_use]
    pub fn is(&self, other: &Self) -> bool {
        self.root_before == other.root_before
            && self.root_after == other.root_after
            && self.rescopes == other.rescopes
            && self.scope == other.scope
            && self.debt_epoch == other.debt_epoch
            && self.held_ver == other.held_ver
    }

    /// Does the step move at most `max_movers` files and `max_bytes` bytes,
    /// by their metadata alone?
    #[must_use]
    pub fn within(&self, ws_root: &fs::WorkspaceRoot, max_movers: usize, max_bytes: u64) -> bool {
        if self.moved.len() > max_movers {
            return false;
        }
        let mut bytes: u64 = 0;
        for (path, moved) in &self.moved {
            if moved.after.is_some()
                && let Ok(meta) = std::fs::metadata(ws_root.0.join(path))
            {
                bytes = bytes.saturating_add(meta.len());
            }
            if let Some(held) = self.held.identity(path) {
                bytes = bytes.saturating_add(held.len);
            }
        }
        bytes <= max_bytes
    }

    /// Requested heap the step owns; its handles as the watcher counts them.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let nodes = model::allocation::btree_bytes::<String, Moved>(self.moved.len())
            .saturating_add(model::allocation::btree_bytes::<String, u64>(
                self.held_ver.len(),
            ));
        self.moved
            .keys()
            .fold(nodes, |bytes, path| bytes.saturating_add(path.capacity()))
            .saturating_add(
                self.held_ver
                    .keys()
                    .fold(0usize, |bytes, path| bytes.saturating_add(path.capacity())),
            )
            .saturating_add(self.held.heap_bytes())
            .saturating_add(self.root_before.0.capacity())
            .saturating_add(self.root_after.0.capacity())
    }

    /// The step before this one on some path, `told`, reached the hooks with
    /// the bodies in `minted` (stamped at `new_ver`). Where this step still
    /// holds the exact body version `told` started from, it rebases onto
    /// `minted.after` at `new_ver`, so no hook sees one change twice and a
    /// commit that restored an older digest is never misattributed to `told`.
    pub fn rebase(&mut self, told: &Step, minted: &Minted, new_ver: u64) {
        let (fewer, more) = if self.moved.len() < told.moved.len() {
            (&self.moved, &told.moved)
        } else {
            (&told.moved, &self.moved)
        };
        for path in fewer.keys().filter(|path| more.contains_key(*path)) {
            if minted.after.identity(path).is_some()
                && self.held_ver.get(path) == told.held_ver.get(path)
            {
                self.held.share(&minted.after, path);
                self.held_ver.insert(path.clone(), new_ver);
            }
        }
    }

    /// The members it moved whose body at its start is not among its handles,
    /// or is not among the bytes `before`.
    fn lagging(&self, before: &Bodies) -> BTreeSet<String> {
        let moved = self.moved.iter().filter(|(path, moved)| {
            let body = self.held.identity(path).map(|body| body.digest);
            moved.before.is_some() && (body != moved.before || !before.contains_key(*path))
        });
        moved.map(|(path, _)| path.clone()).collect()
    }

    fn prepare(
        &self,
        ws_root: &fs::WorkspaceRoot,
        after: Bodies,
    ) -> std::io::Result<fs::PreparedBaseline> {
        preparer(ws_root, self.retention.as_ref()).prepare_snapshot(after.into_iter().collect())
    }
}

/// An unprimed watcher that prepares bodies for `retention`.
fn preparer(
    ws_root: &fs::WorkspaceRoot,
    retention: Option<&std::sync::Arc<dyn model::bytes::ByteRetention>>,
) -> fs::Watcher {
    retention.map_or_else(
        || fs::Watcher::new(ws_root.clone()),
        |retention| fs::Watcher::with_retention(ws_root.clone(), retention.clone()),
    )
}

/// Whether a `pin_bytes` or `retention.retain` / `prepare_snapshot` failure is
/// retryable (residency admission refusal or transient OS I/O error) versus
/// lasting (e.g. `ENOSPC`, `EROFS`, `EACCES`, `EIO`, `InvalidData`, corrupt or
/// missing backing, or self-blocked lease, which no retry clears).
#[must_use]
pub fn is_retryable_pin_error(err: &std::io::Error) -> bool {
    model::catalog::is_transient(err)
        || matches!(
            err.kind(),
            std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
        )
}

/// Prepare raw `(path, bytes)` entries for `retention` off any ring-state lock,
/// preparing per path so one failing entry never drops the others.
pub fn prepare_bodies(
    ws_root: &fs::WorkspaceRoot,
    retention: Option<&std::sync::Arc<dyn model::bytes::ByteRetention>>,
    bodies: Vec<(String, Vec<u8>)>,
) -> fs::PreparedBaseline {
    if bodies.is_empty() {
        return fs::PreparedBaseline::default();
    }
    let prep = preparer(ws_root, retention);
    let mut prepared = fs::PreparedBaseline::default();
    for (path, bytes) in bodies {
        match prep.prepare_snapshot(vec![(path.clone(), bytes)]) {
            Ok(one) => prepared.extend(one),
            Err(error) => {
                timing::say!("watch: prepared body stays unread for {path}: {error}");
            }
        }
    }
    prepared
}

impl WatchState {
    /// Requested heap this watch state owns: the watcher
    /// ([`fs::Watcher::heap_bytes`]), the baseline root and the scope's
    /// domain rules. The inline struct is its owner's.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let Self {
            watcher,
            root,
            scope,
            unread,
            rescopes: _,
            behind,
            next_ver: _,
            base_ver: _,
            body_ver,
            debt,
            debt_epoch: _,
        } = self;
        let spine = unread
            .capacity()
            .saturating_mul(size_of::<fs::domain::Scope>());
        watcher
            .heap_bytes()
            .saturating_add(unread.iter().fold(spine, |bytes, scope| {
                bytes.saturating_add(scope.domain.heap_bytes())
            }))
            .saturating_add(root.as_ref().map_or(0, |root| root.0.capacity()))
            .saturating_add(scope.as_ref().map_or(0, |scope| {
                let fs::domain::Scope { config: _, domain } = scope;
                domain.heap_bytes()
            }))
            .saturating_add(behind.keys().fold(
                model::allocation::btree_bytes::<String, [u8; 32]>(behind.len()),
                |bytes, path| bytes.saturating_add(path.capacity()),
            ))
            .saturating_add(body_ver.keys().fold(
                model::allocation::btree_bytes::<String, u64>(body_ver.len()),
                |bytes, path| bytes.saturating_add(path.capacity()),
            ))
            .saturating_add(debt.iter().fold(
                model::allocation::btree_bytes::<String, fs::PreparedBaseline>(debt.len()),
                |bytes, (path, body)| {
                    bytes
                        .saturating_add(path.capacity())
                        .saturating_add(body.heap_bytes())
                },
            ))
    }

    /// An unprimed watcher for `root`: the first reconcile adopts the world as
    /// its baseline and emits nothing.
    #[must_use]
    pub fn new(root: &fs::WorkspaceRoot) -> Self {
        WatchState {
            watcher: fs::Watcher::new(root.clone()),
            root: None,
            scope: None,
            unread: Vec::new(),
            rescopes: 0,
            behind: BTreeMap::new(),
            next_ver: 0,
            base_ver: 0,
            body_ver: BTreeMap::new(),
            debt: BTreeMap::new(),
            debt_epoch: 0,
        }
    }

    /// An unprimed watcher with host-owned retained baseline versions.
    #[must_use]
    pub fn with_retention(
        root: &fs::WorkspaceRoot,
        retention: std::sync::Arc<dyn model::bytes::ByteRetention>,
    ) -> Self {
        Self {
            watcher: fs::Watcher::with_retention(root.clone(), retention),
            root: None,
            scope: None,
            unread: Vec::new(),
            rescopes: 0,
            behind: BTreeMap::new(),
            next_ver: 0,
            base_ver: 0,
            body_ver: BTreeMap::new(),
            debt: BTreeMap::new(),
            debt_epoch: 0,
        }
    }

    /// Allocate the next monotonic body version.
    pub fn bump_ver(&mut self) -> u64 {
        self.next_ver += 1;
        self.next_ver
    }

    fn entry_ver(&self, path: &str) -> u64 {
        self.body_ver.get(path).copied().unwrap_or(self.base_ver)
    }

    fn reset_versions(&mut self) {
        self.base_ver = self.bump_ver();
        self.body_ver.clear();
    }

    /// The leaf `path` has at the watch root.
    fn told_leaf(&self, path: &str) -> Option<[u8; 32]> {
        let behind = self.behind.get(path).copied();
        behind.or_else(|| self.watcher.entry_leaf(path))
    }

    /// Every path whose leaf in `leaves` is not its leaf at the watch root.
    /// `None` until primed.
    fn moves(&self, leaves: &BTreeMap<String, [u8; 32]>) -> Option<BTreeMap<String, Moved>> {
        let diff = self.watcher.diff_leaves(leaves)?;
        let paths = diff.removed.into_iter().chain(diff.added);
        let paths = paths.chain(diff.changed);
        Some(
            paths
                .chain(self.behind.keys().cloned())
                .filter_map(|path| {
                    let moved = Moved {
                        before: self.told_leaf(&path),
                        after: leaves.get(&path).copied(),
                    };
                    (moved.before != moved.after).then_some((path, moved))
                })
                .collect(),
        )
    }

    /// [`Self::moves`] as [`Self::follow`] takes them.
    #[must_use]
    pub fn moves_onto(
        &self,
        leaves: &BTreeMap<String, [u8; 32]>,
    ) -> BTreeMap<String, Option<[u8; 32]>> {
        let moves = self.moves(leaves).unwrap_or_default();
        moves
            .into_iter()
            .map(|(path, moved)| (path, moved.after))
            .collect()
    }

    /// Whether any lagging entry carries [`Self::follow_blind`]'s zero
    /// sentinel digest (so an `O(moved)` journal cannot prove that path's
    /// real digest matches the baseline).
    #[must_use]
    pub fn has_blind_leaves(&self) -> bool {
        self.behind.values().any(|digest| *digest == [0; 32])
    }

    /// The change from the watch root to `seen`. `None` when the watch is
    /// unprimed or stands on that root.
    #[must_use]
    pub fn step(&self, seen: &Observation) -> Option<Step> {
        let root_before = self.root.clone().filter(|root| *root != seen.root)?;
        let moved = self.moves(&seen.leaves)?;
        Some(self.build_step(root_before, seen.root.clone(), seen.scope.clone(), moved))
    }

    /// `O(moved)` counterpart of [`Self::step`]: constructs the exact same
    /// [`Step`] from only the paths whose leaf moved in the memo since
    /// `self.root`, without cloning or diffing the full corpus leaf map.
    ///
    /// Caller must ensure `self.root` matches the root from which
    /// `moved_leaves` was derived and `!self.has_blind_leaves()`.
    #[must_use]
    pub fn step_moved(
        &self,
        root_after: &Root,
        scope: &fs::domain::Scope,
        moved_leaves: &BTreeMap<String, Option<[u8; 32]>>,
    ) -> Option<Step> {
        let root_before = self.root.clone().filter(|root| *root != *root_after)?;
        if !self.watcher.is_primed() {
            return None;
        }
        let mut moved = BTreeMap::new();
        for (path, &after) in moved_leaves {
            let before = self.told_leaf(path);
            if before != after {
                moved.insert(path.clone(), Moved { before, after });
            }
        }
        Some(self.build_step(root_before, root_after.clone(), scope.clone(), moved))
    }

    fn build_step(
        &self,
        root_before: Root,
        root_after: Root,
        scope: fs::domain::Scope,
        moved: BTreeMap<String, Moved>,
    ) -> Step {
        let before = moved.iter().filter(|(_, moved)| moved.before.is_some());
        let mut held = self
            .watcher
            .clone_entries(before.map(|(path, _)| path.as_str()));
        for (path, moved) in &moved {
            if moved.before.is_some()
                && let Some(debt_body) = self.debt.get(path)
            {
                held.share(debt_body, path);
            }
        }
        let held_ver = moved
            .keys()
            .map(|path| (path.clone(), self.entry_ver(path)))
            .collect();
        Step {
            root_before,
            root_after,
            scope_before: self.scope.clone(),
            scope,
            unread: self.unread.clone(),
            rescopes: self.rescopes,
            moved,
            held,
            held_ver,
            debt_epoch: self.debt_epoch,
            retention: self.watcher.retention().cloned(),
        }
    }

    /// Refresh a [`Step`]'s held bodies, versions, and debt epoch from the
    /// current watch state right before reserving it under `ring.state`
    /// (R9 row 11 / R1 row 4 / R2 P1 #5 fallback path, in case a concurrent
    /// drain rebased, settled debt, or absorbed while `stage` ran off lock).
    pub fn refresh_step(&self, step: &mut Step) {
        let before = step
            .moved
            .iter()
            .filter(|(_, moved)| moved.before.is_some());
        let mut held = self
            .watcher
            .clone_entries(before.map(|(path, _)| path.as_str()));
        for (path, moved) in &step.moved {
            if moved.before.is_some()
                && let Some(debt_body) = self.debt.get(path)
            {
                held.share(debt_body, path);
            }
        }
        step.held = held;
        step.held_ver = step
            .moved
            .keys()
            .map(|path| (path.clone(), self.entry_ver(path)))
            .collect();
        step.debt_epoch = self.debt_epoch;
    }

    /// Move the watch root over `step`. `after` are the bodies read for it;
    /// the rest lag.
    fn take(&mut self, step: &Step, after: fs::PreparedBaseline) -> Retired {
        let moved = step.moved.iter();
        let moved = moved.map(|(path, moved)| (path.clone(), moved.after));
        let mut retired = self.move_onto(moved.collect(), &step.scope, &step.root_after);
        retired.0.extend(self.absorb(after).0);
        retired
    }

    /// Stand on `root` under `scope`: the leaf set at the watch root with
    /// `moved` replaced. Every member it names lags until [`Self::absorb`].
    ///
    /// Invariant (PR #692 R1): any `debt` entry whose path is removed from
    /// `behind` or overwritten with a different leaf is infallibly cleared and
    /// returned in `Retired` so no debt can ever outlive its `behind` leaf.
    fn move_onto(
        &mut self,
        moved: BTreeMap<String, Option<[u8; 32]>>,
        scope: &fs::domain::Scope,
        root: &Root,
    ) -> Retired {
        let mut removed = Vec::new();
        let mut debt_retired = Vec::new();
        for (path, leaf) in moved {
            if let Some(leaf) = leaf {
                let changed = self.behind.get(&path) != Some(&leaf);
                self.behind.insert(path.clone(), leaf);
                if changed && let Some(body) = self.debt.remove(&path) {
                    debt_retired.push(body);
                }
            } else {
                self.behind.remove(&path);
                if let Some(body) = self.debt.remove(&path) {
                    debt_retired.push(body);
                }
                let ver = self.bump_ver();
                self.body_ver.insert(path.clone(), ver);
                removed.push(path);
            }
        }
        if !debt_retired.is_empty() {
            self.debt_epoch = self.debt_epoch.wrapping_add(1);
        }
        let retired = self
            .watcher
            .advance(fs::PreparedBaseline::default(), &removed);
        self.root = Some(root.clone());
        let scope_retired = self.take_scope(scope);
        debt_retired.push(retired);
        debt_retired.extend(scope_retired.0);
        Retired(debt_retired)
    }

    /// Take the bodies that are the lagging members' at the watch root,
    /// skipping any path that still carries unsettled hook debt so skipped,
    /// flock-busy, or errored debt remains lagging in `self.behind` for retry
    /// (P1 #3, P1 #5, P0 flock-busy).
    pub fn absorb(&mut self, bodies: fs::PreparedBaseline) -> Retired {
        let (bodies, rest) = if self.debt.is_empty() {
            bodies.split_matching(&self.behind)
        } else {
            let eligible: BTreeMap<String, [u8; 32]> = self
                .behind
                .iter()
                .filter(|(path, _)| !self.debt.contains_key(*path))
                .map(|(path, leaf)| (path.clone(), *leaf))
                .collect();
            bodies.split_matching(&eligible)
        };
        let absorbed: Vec<String> = self
            .behind
            .keys()
            .filter(|path| !self.debt.contains_key(*path) && bodies.identity(path).is_some())
            .cloned()
            .collect();
        let retired = self.watcher.advance(bodies, &[]);
        for path in absorbed {
            let ver = self.bump_ver();
            self.body_ver.insert(path, ver);
        }
        let watcher = &self.watcher;
        self.behind
            .retain(|path, leaf| watcher.entry_leaf(path) != Some(*leaf));
        let mut all_retired = vec![rest, retired];
        if !self.debt.is_empty() {
            let orphaned: Vec<String> = self
                .debt
                .keys()
                .filter(|path| !self.behind.contains_key(*path))
                .cloned()
                .collect();
            if !orphaned.is_empty() {
                for path in orphaned {
                    if let Some(body) = self.debt.remove(&path) {
                        all_retired.push(body);
                    }
                }
                self.debt_epoch = self.debt_epoch.wrapping_add(1);
            }
        }
        Retired(all_retired)
    }

    /// The lagging members, for [`Self::absorb`]. `None` when none lags.
    #[must_use]
    pub fn behind(&self) -> Option<Behind> {
        (!self.behind.is_empty()).then(|| Behind {
            leaves: self.behind.clone(),
            retention: self.watcher.retention().cloned(),
        })
    }

    /// Does this watch hold any path whose numbered outside change was told
    /// without reaching the armed hooks (R1 rows 1 & 2)?
    #[must_use]
    pub fn has_debt(&self) -> bool {
        !self.debt.is_empty()
    }

    /// Does `path` currently carry hook debt?
    #[must_use]
    pub fn has_live_debt(&self, path: &str) -> bool {
        self.debt.contains_key(path)
    }

    /// Iterate all paths currently carrying hook debt.
    pub fn live_debt_paths(&self) -> impl Iterator<Item = &str> {
        self.debt.keys().map(String::as_str)
    }

    /// The lagging leaf digest at `watch.root` for `path`, if `path` is behind.
    #[must_use]
    pub fn behind_leaf(&self, path: &str) -> Option<[u8; 32]> {
        self.behind.get(path).copied()
    }

    /// Clone retained unfed `before` handles for any debt paths named in `paths`.
    #[must_use]
    pub fn debt_handles(&self, paths: &[String]) -> Vec<(String, fs::PreparedBaseline)> {
        paths
            .iter()
            .filter_map(|path| Some((path.clone(), self.debt.get(path)?.clone())))
            .collect()
    }

    /// Clone retained unfed `before` handles for debt paths whose lagging leaf
    /// at `watch.root` matches `bodies` (R1 row 1).
    #[must_use]
    pub fn matching_debt_handles(
        &self,
        bodies: &fs::PreparedBaseline,
    ) -> Vec<(String, fs::PreparedBaseline)> {
        self.debt
            .iter()
            .filter(|(path, _)| {
                self.behind.get(*path).is_some_and(|leaf| {
                    bodies.identity(path).map(|body| body.digest) == Some(*leaf)
                })
            })
            .map(|(path, held)| (path.clone(), held.clone()))
            .collect()
    }

    /// Does `path` still carry hook debt whose lagging leaf at `watch.root`
    /// matches `bodies`?
    #[must_use]
    pub fn is_matching_debt(&self, path: &str, bodies: &fs::PreparedBaseline) -> bool {
        self.debt.contains_key(path)
            && self
                .behind
                .get(path)
                .is_some_and(|leaf| bodies.identity(path).map(|body| body.digest) == Some(*leaf))
    }

    /// Clear settled debt paths, returning their retired handles to drop off lock.
    pub fn clear_debt<'a>(&mut self, paths: impl IntoIterator<Item = &'a str>) -> Retired {
        let mut retired = Vec::new();
        for path in paths {
            if let Some(body) = self.debt.remove(path) {
                retired.push(body);
            }
        }
        if !retired.is_empty() {
            self.debt_epoch = self.debt_epoch.wrapping_add(1);
        }
        Retired(retired)
    }

    /// Clear every pending hook-debt entry (used when the workspace root
    /// directory itself was replaced on disk so old-root debt can never be
    /// settled off the new root), returning retired handles to drop off lock
    /// and bumping `debt_epoch`. Preserves `debt ⊆ behind` (`debt` is empty)
    /// while leaving `behind` accurate for `watch.step` against `self.root`.
    pub fn clear_all_debt(&mut self) -> Retired {
        if self.debt.is_empty() {
            return Retired::default();
        }
        let retired = std::mem::take(&mut self.debt).into_values().collect();
        self.debt_epoch = self.debt_epoch.wrapping_add(1);
        Retired(retired)
    }

    /// `told` reached the hooks with `bodies` (stamped at `new_ver`). A member
    /// that still lags at the exact body version `told` started from advances
    /// onto `bodies` at `new_ver`.
    fn rebase(&mut self, told: &Step, bodies: &fs::PreparedBaseline, new_ver: u64) -> Retired {
        let mut newer = fs::PreparedBaseline::default();
        let mut bumped = Vec::new();
        for path in self.behind.keys() {
            if told.moved.contains_key(path)
                && bodies.identity(path).is_some()
                && told.held_ver.get(path) == Some(&self.entry_ver(path))
            {
                newer.share(bodies, path);
                bumped.push(path.clone());
            }
        }
        for path in bumped {
            self.body_ver.insert(path, new_ver);
        }
        Retired(vec![self.watcher.advance(newer, &[])])
    }

    /// Follow a recorded commit: `moved` are its own leaves (merkle-spec §6.1,
    /// the overlay journal), `scope` and `root` where it left the corpus. Its
    /// files are re-read; one already rewritten lags, and the next step tells
    /// the rewrite.
    pub fn follow(
        &mut self,
        ws_root: &fs::WorkspaceRoot,
        moved: BTreeMap<String, Option<[u8; 32]>>,
        scope: &fs::domain::Scope,
        root: &Root,
    ) -> Retired {
        self.follow_written(ws_root, moved, fs::PreparedBaseline::default(), scope, root)
    }

    /// Like [`Self::follow`], absorbing pre-prepared written bodies directly so
    /// a racing outside overwrite on disk never drops a commit's own body
    /// (R9 row 12). Any moved path absent from `written` falls back to a
    /// verified disk read.
    pub fn follow_written(
        &mut self,
        ws_root: &fs::WorkspaceRoot,
        moved: BTreeMap<String, Option<[u8; 32]>>,
        written: fs::PreparedBaseline,
        scope: &fs::domain::Scope,
        root: &Root,
    ) -> Retired {
        let mut missing = BTreeMap::new();
        for (path, leaf) in &moved {
            if let Some(leaf) = leaf
                && written.identity(path).map(|body| body.digest) != Some(*leaf)
            {
                missing.insert(path.clone(), *leaf);
            }
        }
        let mut retired = self.move_onto(moved, scope, root);
        retired.0.extend(self.absorb(written).0);
        if !missing.is_empty() {
            let own = Behind {
                leaves: missing,
                retention: self.watcher.retention().cloned(),
            };
            retired.0.extend(self.absorb(own.read(ws_root)).0);
        }
        retired
    }

    /// [`Self::follow`] a commit whose leaves nobody can name: the files its
    /// frame names lag with a leaf no bytes have. When `rescoped` is true
    /// (`frame.rescope.is_some()`), departing members were collapsed out of
    /// `files` and this blind fallback lacks the new scope, so all remaining
    /// `self.debt` is cleared honestly (PR #692 R2 P1 #1).
    pub fn follow_blind(&mut self, files: &[DeltaFile], rescoped: bool, root: &Root) -> Retired {
        let Some(scope) = self.scope.clone() else {
            return Retired::default();
        };
        let paths = files.iter().map(|file| &file.path);
        let paths = paths.chain(files.iter().filter_map(|file| file.from_path.as_ref()));
        let members = paths.filter(|path| scope.domain.contains(std::path::Path::new(&path.0)));
        let moved = members.map(|path| (path.0.clone(), Some([0; 32])));
        let mut retired = self.move_onto(moved.collect(), &scope, root);
        if rescoped && !self.debt.is_empty() {
            for (_, body) in std::mem::take(&mut self.debt) {
                retired.0.push(body);
            }
            self.debt_epoch = self.debt_epoch.wrapping_add(1);
        }
        retired
    }

    /// What the corpus did after the numbered `step` to the paths it moved.
    /// `later`: the numbered steps behind it, in order. The caller took the
    /// step's own bytes first ([`Late::read`]), and no commit is between its
    /// rename and its record: a path whose bytes were gone by then was moved
    /// by a change that is told, or by an outside one still to be numbered.
    #[must_use]
    pub fn since(
        &self,
        step: &Step,
        later: &[std::sync::Arc<Step>],
        handed: Option<&fs::PreparedBaseline>,
    ) -> Since {
        let mut since = Since::default();
        for (path, moved) in &step.moved {
            if moved.after.is_none() {
                // Back in the corpus, so what is on disk is no sign that the
                // removed file stayed. One the step's rules dropped did stay.
                if step.scope.domain.contains(std::path::Path::new(path))
                    && self.told_leaf(path).is_some()
                {
                    since.back.insert(path.clone());
                }
                continue;
            }
            // Pre-commit bytes handed by a write door before its rename/unlink
            // carry the burst's exact `after` leaf (Row E).
            if let Some(handed) = handed
                && handed.identity(path).map(|body| body.digest) == moved.after
            {
                since.committed.share(handed, path);
                continue;
            }
            // The body the last commit left before an outside hand moved the
            // path again; it can be the step's own, put back. Provenance is
            // decided by body version rather than digest equality (R9 row 12):
            // any retained body installed after `step` came from a commit
            // between `step` and `next` (or `self`).
            let next = later
                .iter()
                .find_map(|next| Some((next, next.moved.get(path)?.before)));
            let own;
            let (held, held_ver, told) = if let Some((next, before)) = next {
                (&next.held, next.held_ver.get(path).copied(), before)
            } else {
                own = self.watcher.clone_entries(std::iter::once(path.as_str()));
                (&own, Some(self.entry_ver(path)), self.told_leaf(path))
            };
            let body = held.identity(path).map(|body| body.digest);
            if body.is_some() && (body == told || held_ver != step.held_ver.get(path).copied()) {
                since.committed.share(held, path);
            } else if next.is_none() && told == moved.after {
                since.standing.insert(path.clone());
            }
        }
        since
    }

    /// Does the baseline stand on `root` taken under `scope`? A config can
    /// move the scope and no leaf, so a matching root alone does not say so.
    #[must_use]
    pub fn stands_at(&self, root: &str, scope: &fs::domain::Scope) -> bool {
        self.root.as_ref().is_some_and(|at| at.0 == root) && self.scope.as_ref() == Some(scope)
    }

    /// The scope the baseline was taken under (`None`: unprimed).
    #[must_use]
    pub fn scope(&self) -> Option<&fs::domain::Scope> {
        self.scope.as_ref()
    }

    /// How many steps moved the scope. Read before an observation made without
    /// the write flock, it tells [`Self::all_read`] whether a door re-scoped
    /// since.
    #[must_use]
    pub fn rescopes(&self) -> u64 {
        self.rescopes
    }

    /// The baseline holds a full observation made after [`Self::rescopes`]
    /// answered `at`: every file the doors' rules admitted is in it, so a path
    /// added from here on is a birth. Without effect when a door re-scoped
    /// since `at`.
    pub fn all_read(&mut self, at: u64) {
        if self.rescopes == at {
            self.unread = Vec::new();
        }
    }

    /// Take `scope` with the baseline. The step may stand on a memo that has not
    /// read what `scope` admits, so the scope it replaces is kept.
    ///
    /// When `scope` changes, any entries outside `scope.domain` are pruned from
    /// `behind`, `debt`, and `watcher` (bumping `debt_epoch` and `body_ver`),
    /// returning retired handles for release outside `ring.state` (PR #692 R2 P1 #1).
    pub fn take_scope(&mut self, scope: &fs::domain::Scope) -> Retired {
        let mut retired = Vec::new();
        if let Some(before) = self.scope.replace(scope.clone())
            && before != *scope
        {
            self.rescopes += 1;
            if !self.unread.contains(&before) {
                self.unread.push(before);
            }
            let domain = &scope.domain;
            let behind_out: Vec<String> = self
                .behind
                .keys()
                .filter(|path| !domain.contains(std::path::Path::new(path.as_str())))
                .cloned()
                .collect();
            for path in &behind_out {
                self.behind.remove(path);
            }
            let debt_out: Vec<String> = self
                .debt
                .keys()
                .filter(|path| !domain.contains(std::path::Path::new(path.as_str())))
                .cloned()
                .collect();
            let mut debt_changed = false;
            for path in &debt_out {
                if let Some(body) = self.debt.remove(path) {
                    retired.push(body);
                    debt_changed = true;
                }
            }
            if debt_changed {
                self.debt_epoch = self.debt_epoch.wrapping_add(1);
            }
            let (watcher_out, watcher_retired) = self.watcher.retain_domain(domain);
            retired.push(watcher_retired);
            let mut pruned: BTreeSet<String> = behind_out.into_iter().collect();
            pruned.extend(debt_out);
            pruned.extend(watcher_out);
            for path in pruned {
                let ver = self.bump_ver();
                self.body_ver.insert(path, ver);
            }
        }
        Retired(retired)
    }

    /// The baseline root this watcher last rebased on (`None`: unprimed).
    ///
    /// Lets a driver decide whether a reconcile has anything to do before
    /// paying for one: the registry's detector compares a freshly folded disk
    /// root against this before taking the workspace write flock.
    #[must_use]
    pub fn root(&self) -> Option<&Root> {
        self.root.as_ref()
    }
}

/// One observation of the corpus: `root` folds `leaves` under `scope`, all
/// three read together. A baseline takes the three as one, so no part of it
/// can come from a later state of the disk (merkle-spec §6.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// The served root.
    pub root: Root,
    /// Each member's leaf digest, UTF-8-spellable names only: the same floor
    /// the byte snapshot has (`domain_snapshot` drops non-UTF-8 NAMES from its
    /// `files` while their leaves keep folding; a `wire::Path` cannot spell
    /// them).
    pub leaves: BTreeMap<String, [u8; 32]>,
    /// The config file in effect and its rules.
    pub scope: fs::domain::Scope,
}

/// A full disk baseline captured off `ring.state` under the workspace write
/// flock, ready to install into an unprimed [`WatchState`] after re-verifying
/// root identity (PR #732 R1 P1 #1).
#[derive(Debug)]
pub struct CapturedBaseline {
    prepared: fs::PreparedBaseline,
    root: Root,
    scope: fs::domain::Scope,
}

/// Capture a full disk baseline without holding `ring.state` (mirrors
/// [`reconcile`]'s unprimed arm, streaming when a retention provider is set).
///
/// # Errors
/// Walking, reading, or preparing retention fails.
pub fn capture_baseline(
    ws_root: &fs::WorkspaceRoot,
    retention: Option<&std::sync::Arc<dyn model::bytes::ByteRetention>>,
) -> Result<CapturedBaseline, Box<ErrorBody>> {
    if let Some(retention) = retention {
        let watcher = fs::Watcher::with_retention(ws_root.clone(), retention.clone());
        let (prepared, root, scope) = capture_streamed(ws_root, &watcher)?;
        return Ok(CapturedBaseline {
            prepared,
            root,
            scope,
        });
    }
    let (files, folded, scope) =
        fs::domain_snapshot_scoped(ws_root).map_err(|e| snapshot_error(&e))?;
    let root = Root(folded.0);
    let prepared = fs::Watcher::new(ws_root.clone())
        .prepare_snapshot(files)
        .map_err(|error| backing_error(&error))?;
    Ok(CapturedBaseline {
        prepared,
        root,
        scope,
    })
}

/// Install a [`CapturedBaseline`] into an unprimed [`WatchState`]. Returns
/// `Some(Retired)` when installed (caller drops off-lock), or `None` if
/// `watch` was already primed concurrently.
pub fn install_baseline(watch: &mut WatchState, captured: CapturedBaseline) -> Option<Retired> {
    if watch.root.is_some() {
        return None;
    }
    let retired = watch.watcher.replace(captured.prepared);
    watch.reset_versions();
    watch.root = Some(captured.root);
    watch.scope = Some(captured.scope);
    Some(Retired(vec![retired]))
}

/// One reconcile step. Returns the emitted external frame, if any — the caller
/// flushes it to subscribers.
///
/// The caller owns the schedule: both drivers are single-producer per ring,
/// which is what keeps the chain contiguous — a second concurrent producer
/// would duplicate a `seq` or break the root chain, and no lock inside this
/// function could repair that. The registry holds the workspace write flock so
/// no batch is observed mid-landing.
///
/// # Errors
/// A snapshot or classification failure. Loop drivers should log and retry next
/// cycle: an unreadable workspace is transient, never a reason to tear down a
/// subscription.
pub fn reconcile(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
) -> Result<Option<DeltaFrame>, Box<ErrorBody>> {
    // Priming under a retention provider streams the domain into it rather
    // than holding every member's bytes (merkle-spec §6.4).
    if watch.root.is_none() && !watch.watcher.uses_retention(None) {
        let (prepared, disk_root, scope) = capture_streamed(ws_root, &watch.watcher)?;
        let retired = watch.watcher.replace(prepared);
        watch.reset_versions();
        watch.root = Some(disk_root);
        watch.scope = Some(scope);
        drop(retired);
        return Ok(None);
    }
    let (files, folded, scope) =
        fs::domain_snapshot_scoped(ws_root).map_err(|e| snapshot_error(&e))?;
    let disk_root = Root(folded.0);
    if watch.root.is_none() {
        // Priming: the epoch's baseline is the first successful snapshot.
        let prepared = watch
            .watcher
            .prepare_snapshot(files)
            .map_err(|error| backing_error(&error))?;
        let retired = watch.watcher.replace(prepared);
        watch.reset_versions();
        watch.root = Some(disk_root);
        watch.scope = Some(scope);
        drop(retired);
        return Ok(None);
    }
    let seen = Observation {
        root: disk_root,
        leaves: files
            .into_iter()
            .map(|(path, bytes)| (path, model::leaf_digest(&bytes)))
            .collect(),
        scope,
    };
    let frame = reconcile_delta(ws_root, ring, watch, &seen)?;
    if watch.root.as_ref() == Some(&seen.root) {
        // A full snapshot: nothing a door admitted is left unread.
        watch.unread = Vec::new();
    }
    Ok(frame)
}

/// One reconcile step OFF THE RESIDENT MEMO (merkle-spec §6.7, the watch
/// plane): the caller — the registry's detector, under the workspace write
/// flock — supplies the current observation `seen`, taken from the
/// SHARED memo by a §6.1 door-grade observation. No corpus snapshot is
/// taken: the diff is at digest grain and bytes are read for MOVERS only.
/// Frames are the same mint (`classify_to_wire` over the same
/// [`fs::WatchChanges`] shape), so what a subscriber sees is unchanged.
///
/// An unprimed watch falls to [`reconcile`] — the subscribe-time baseline
/// keeps its one full snapshot.
///
/// A mover whose re-read digest disagrees with the observed leaf — or that
/// vanished before the read — is a MID-CYCLE RACE: the racing write's own
/// event re-fires detection, so this cycle emits nothing, holds its
/// baseline, and the next cadence tells the whole truth once. Emitting the
/// observed root over bytes it does not describe would stamp a frame no
/// corpus state ever had.
///
/// The baseline takes the observation's scope with its leaves, also when the
/// root did not move: a config whose own rules exclude it, or a legacy one,
/// changes the scope and no leaf. The config on disk can be ahead of all
/// three, and the frame that tells its edit is a later one (§ A.9).
///
/// §52 non-UTF-8 CONTENT classifies normally.
///
/// # Errors
/// Reading a mover fails with anything but absence. Loop drivers log and
/// retry next cycle.
pub fn reconcile_delta(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    seen: &Observation,
) -> Result<Option<DeltaFrame>, Box<ErrorBody>> {
    if watch.root.is_none() {
        return reconcile(ws_root, ring, watch);
    }
    let Some(step) = watch.step(seen) else {
        drop(watch.take_scope(&seen.scope));
        return Ok(None);
    };
    let Some(minted) = stage(ws_root, &step)? else {
        return Ok(None);
    };
    let (frame, retired) = publish(ring, watch, &step, minted);
    drop(retired);
    Ok(Some(frame))
}

/// Bytes by path.
pub type Bodies = BTreeMap<String, Vec<u8>>;

/// The members of a baseline whose bodies lag, with where theirs belong.
#[derive(Debug)]
pub struct Behind {
    leaves: BTreeMap<String, [u8; 32]>,
    retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
}

impl Behind {
    /// Read the lagging bodies that are still on disk, for
    /// [`WatchState::absorb`]. One that is not there, or that its backing
    /// refuses, goes on lagging.
    pub fn read(&self, ws_root: &fs::WorkspaceRoot) -> fs::PreparedBaseline {
        self.read_with_fault(ws_root).0
    }

    /// Like [`Self::read`], also returning the per-path set of lagging paths
    /// that hit a retryable transient disk read error
    /// (`Interrupted`/`WouldBlock`/`TimedOut`) or retryable
    /// `prepare_snapshot` / `retention.retain` failure
    /// ([`is_retryable_pin_error`]), reading via [`fs::read_member_nofollow`]
    /// (never following symlinks) and preparing each path individually so one
    /// failing path never drops the remaining batch bodies and lasting errors
    /// (`ENOSPC`, `EROFS`, `EACCES`, `EIO`, `InvalidData`) are not misclassified
    /// as retryable (PR #716 R2 P1 #2, P2 `watch.rs:1164`).
    pub fn read_with_fault(
        &self,
        ws_root: &fs::WorkspaceRoot,
    ) -> (fs::PreparedBaseline, BTreeSet<String>) {
        let prep = preparer(ws_root, self.retention.as_ref());
        let mut prepared = fs::PreparedBaseline::default();
        let mut retryable_faults = BTreeSet::new();
        for (path, leaf) in &self.leaves {
            let bytes = match fs::read_member_nofollow(&ws_root.0, std::path::Path::new(path)) {
                Ok(Some(bytes)) if model::leaf_digest(&bytes) == *leaf => bytes,
                Err(e) if is_retryable_pin_error(&e) => {
                    timing::say!("watch: transient read error for lagging {path}: {e}");
                    retryable_faults.insert(path.clone());
                    continue;
                }
                Ok(_) | Err(_) => continue,
            };
            match prep.prepare_snapshot(vec![(path.clone(), bytes)]) {
                Ok(one) => prepared.extend(one),
                Err(error) => {
                    timing::say!("watch: a baseline body stays unread for {path}: {error}");
                    if is_retryable_pin_error(&error) {
                        retryable_faults.insert(path.clone());
                    }
                }
            }
        }
        (prepared, retryable_faults)
    }
}

/// A [`Step`] read, classified and run through the armed hooks: all its frame
/// needs but a `seq`.
#[derive(Debug)]
pub struct Minted {
    payload: Payload,
    after: fs::PreparedBaseline,
    /// Modified paths whose `after` body was unseen and did not feed a hook
    /// (R1 rows 1 & 2): recorded as hook debt on `WatchState`.
    unfed: BTreeSet<String>,
}

impl Minted {
    /// Modified paths whose `after` body was unseen and did not feed a hook.
    #[must_use]
    pub fn unfed(&self) -> &BTreeSet<String> {
        &self.unfed
    }

    /// Already-verified `after` bodies prepared for this minted frame.
    #[must_use]
    pub fn after_baseline(&self) -> &fs::PreparedBaseline {
        &self.after
    }
}

#[derive(Debug)]
struct Payload {
    classified: Classified,
    effects: Vec<wire::EffectEnvelope>,
}

/// What happened to a numbered step's paths before its frame was minted
/// ([`WatchState::since`]).
#[derive(Debug, Default)]
pub struct Since {
    /// Removed paths the corpus has again.
    back: BTreeSet<String>,
    /// The bodies commits left on paths the step moved.
    committed: fs::PreparedBaseline,
    /// Paths still at the step's own leaf as far as anyone told: whoever took
    /// the bytes off the disk is not told yet, or is about to put them back.
    standing: BTreeSet<String>,
}

impl Since {
    /// Whether `since` holds a committed body for `path`.
    #[must_use]
    pub fn has_committed(&self, path: &str) -> bool {
        self.committed.identity(path).is_some()
    }
}

/// The sides of a step whose exact bytes are gone, and what stands in.
#[derive(Debug, Default)]
struct Unseen {
    before: BTreeSet<String>,
    after: BTreeSet<String>,
    /// Removed paths that are off the disk, whatever is there now.
    gone: BTreeSet<String>,
    /// The bytes a commit left where the step's own are gone. The armed hooks
    /// take these: no hook runs on a commit, so the outside change under it
    /// would reach none.
    committed: Bodies,
}

/// Mint `step` with no lock held: read its movers, each verified against its
/// leaf, retain them, classify, and run the armed hooks. `Ok(None)` when a
/// mover is past its leaf: the file is mid-write, and its own event re-fires
/// detection.
///
/// # Errors
/// A mover, a baseline body or its backing fails. Nothing changed.
pub fn stage(ws_root: &fs::WorkspaceRoot, step: &Step) -> Result<Option<Minted>, Box<ErrorBody>> {
    let Some(after) = read_step(ws_root, step)? else {
        return Ok(None);
    };
    let mut before = Bodies::new();
    for path in step.moved.keys() {
        let body = step.held.pin_bytes(path);
        if let Some(body) = body.map_err(|error| backing_error(&error))? {
            before.insert(path.clone(), body.bytes().to_vec());
        }
    }
    let unseen = Unseen {
        before: step.lagging(&before),
        ..Unseen::default()
    };
    let payload = mint(ws_root, step, before, &after, &unseen);
    let after = step
        .prepare(ws_root, after)
        .map_err(|error| backing_error(&error))?;
    Ok(Some(Minted {
        payload,
        after,
        unfed: BTreeSet::new(),
    }))
}

/// The new bytes of every member `step` moved, each verified against its leaf.
/// `Ok(None)` when one is past it.
fn read_step(ws_root: &fs::WorkspaceRoot, step: &Step) -> Result<Option<Bodies>, Box<ErrorBody>> {
    let mut after = Bodies::new();
    for (path, moved) in &step.moved {
        if moved.after.is_some() {
            let Some(bytes) = read_verified(ws_root, path, moved.after)? else {
                return Ok(None);
            };
            after.insert(path.clone(), bytes);
        }
    }
    Ok(Some(after))
}

/// The bytes there still are for a step whose place is already numbered and
/// whose followers wait. It always mints ([`Self::mint`]): a file whose body is
/// gone or refused is told without its rev and nodes.
#[derive(Debug)]
pub struct Late {
    before: Bodies,
    after: Bodies,
    unseen: Unseen,
    /// Is something on disk that the step did not leave there?
    overtaken: bool,
}

impl Late {
    /// Read `step`. `kept` are the bytes of its files that the door numbering
    /// it had in hand ([`Step::own_bytes`]); `handed` are pre-commit bytes a
    /// write door captured before renaming or unlinking (Row E / Row D).
    #[must_use]
    pub fn read(
        ws_root: &fs::WorkspaceRoot,
        step: &Step,
        kept: &Bodies,
        handed: Option<&fs::PreparedBaseline>,
    ) -> Self {
        let mut late = Late {
            before: Bodies::new(),
            after: Bodies::new(),
            unseen: Unseen::default(),
            overtaken: false,
        };
        for (path, moved) in &step.moved {
            if let Ok(Some(body)) = step.held.pin_bytes(path) {
                late.before.insert(path.clone(), body.bytes().to_vec());
            }
            if moved.after.is_none() {
                if ws_root.0.join(path).symlink_metadata().is_err() {
                    late.unseen.gone.insert(path.clone());
                } else {
                    late.overtaken = true;
                }
            } else if let Some(handed) = handed
                && handed.identity(path).map(|body| body.digest) == moved.after
                && let Ok(Some(body)) = handed.pin_bytes(path)
            {
                late.after.insert(path.clone(), body.bytes().to_vec());
            } else if let Some(bytes) = kept.get(path) {
                late.after.insert(path.clone(), bytes.clone());
            } else if let Ok(Some(bytes)) = read_verified(ws_root, path, moved.after) {
                late.after.insert(path.clone(), bytes);
            } else {
                late.unseen.after.insert(path.clone());
                late.overtaken = true;
            }
        }
        late.unseen.before = step.lagging(&late.before);
        late
    }

    /// Take the bytes of missing files from `kept`: a door that replaced one
    /// since [`Self::read`] left them there before its rename.
    pub fn recover(&mut self, kept: &Bodies) {
        for path in std::mem::take(&mut self.unseen.after) {
            if let Some(bytes) = kept.get(&path) {
                self.after.insert(path, bytes.clone());
            } else {
                self.unseen.after.insert(path);
            }
        }
    }

    /// Read once more what was not there at [`Self::read`] and nobody told a
    /// change of: a file saved again in place is empty for a moment.
    pub fn read_again(&mut self, ws_root: &fs::WorkspaceRoot, step: &Step, since: &Since) {
        for path in std::mem::take(&mut self.unseen.after) {
            if since.standing.contains(&path)
                && let Ok(Some(bytes)) = read_verified(ws_root, &path, step.moved[&path].after)
            {
                self.after.insert(path, bytes);
            } else {
                self.unseen.after.insert(path);
            }
        }
    }

    /// Is a file off the disk that nobody told a change of? Minted now, its
    /// change would reach no hook: when its bytes come back no step follows.
    #[must_use]
    pub fn premature(&self, since: &Since) -> bool {
        !self.unseen.after.is_disjoint(&since.standing)
    }
    /// Did another change reach a path of the step before [`Self::read`]? Its
    /// [`Since`] then has to wait out a commit in flight.
    #[must_use]
    pub fn overtaken(&self) -> bool {
        self.overtaken
    }

    /// Classify what was read and run the armed hooks.
    #[must_use]
    pub fn mint(self, ws_root: &fs::WorkspaceRoot, step: &Step, since: &Since) -> Minted {
        let Late {
            before,
            mut after,
            mut unseen,
            overtaken: _,
        } = self;
        unseen.gone.extend(since.back.iter().cloned());
        let mut unfed = BTreeSet::new();
        for path in std::mem::take(&mut unseen.after) {
            let digest = since.committed.identity(&path).map(|body| body.digest);
            let bytes = match since.committed.pin_bytes(&path) {
                Ok(body) => body.map(|body| body.bytes().to_vec()),
                Err(error) => {
                    timing::say!("watch: no hook sees {path} under a commit: {error}");
                    None
                }
            };
            let cancelled =
                step.held.identity(&path).map(|body| body.digest) == step.moved[&path].after;
            match bytes {
                // The step's own bytes, held since a commit or a reader.
                Some(bytes) if digest == step.moved[&path].after => {
                    after.insert(path, bytes);
                    continue;
                }
                // Where the step ends at the old body it is compared with, the
                // outside changes cancel out, and the rest is the commit's own.
                Some(_) if cancelled => {}
                Some(bytes) => {
                    unseen.committed.insert(path.clone(), bytes);
                }
                None => {
                    if digest.is_none()
                        && step.moved[&path].before.is_some()
                        && !cancelled
                        && step.held.identity(&path).is_some()
                    {
                        unfed.insert(path.clone());
                    }
                }
            }
            unseen.after.insert(path);
        }
        let payload = mint(ws_root, step, before, &after, &unseen);
        let after = step.prepare(ws_root, after).unwrap_or_else(|error| {
            timing::say!("watch: the bodies of a late frame stay unread: {error}");
            fs::PreparedBaseline::default()
        });
        Minted {
            payload,
            after,
            unfed,
        }
    }
}

/// Run the armed hooks for settled debt pairs `(path, before, after)` with no
/// actor (§7.1) using a single [`ArmedBatch`], returning `(path, effects)` per
/// evaluated pair (including empty effects when hooks are unarmed or `before == after`
/// so callers know the path was evaluated and its debt may be cleared).
#[must_use]
pub fn settle_debt_effects_by_path(
    ws_root: &fs::WorkspaceRoot,
    pairs: &[(String, Vec<u8>, Vec<u8>)],
) -> Vec<(String, Vec<wire::EffectEnvelope>)> {
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut batch = crate::armed_disk::ArmedBatch::new(ws_root);
    let armed = !batch.never_armed();
    let mut out = Vec::with_capacity(pairs.len());
    for (path, before, after) in pairs {
        let effects = if armed && before != after {
            crate::reaction::feed_landed_change_with_batch_bytes(
                &mut batch,
                path,
                before,
                after,
                policy::ChangeOp::Splice,
                None,
            )
        } else {
            Vec::new()
        };
        out.push((path.clone(), effects));
    }
    out
}

fn mint(
    ws_root: &fs::WorkspaceRoot,
    step: &Step,
    mut before: Bodies,
    after: &Bodies,
    unseen: &Unseen,
) -> Payload {
    let mut changes = fs::WatchChanges::default();
    for (path, moved) in &step.moved {
        let was = before.remove(path).unwrap_or_default();
        let now = after.get(path).cloned().unwrap_or_default();
        match (moved.before, moved.after) {
            (Some(_), Some(_)) => changes.modified.push((path.clone(), was, now)),
            (Some(_), None) => changes.removed.push((path.clone(), was)),
            (None, _) => changes.added.push((path.clone(), now)),
        }
    }
    let classified = classify_to_wire(
        ws_root,
        &changes,
        unseen,
        step.scope_before.as_ref(),
        &step.unread,
        &step.scope,
    );
    let effects = external_effects(ws_root, &changes, unseen);
    Payload {
        classified,
        effects,
    }
}

impl Payload {
    /// The one external frame constructor (§7.3), shared with the commit path.
    fn frame(self, seq: u64, step: &Step) -> DeltaFrame {
        let mut frame = crate::write::assemble_delta(
            seq,
            step.root_before.clone(),
            step.root_after.clone(),
            None, // §7.1: actor ABSENT — never invented
            None, // §7.1: now ABSENT — never invented
            self.classified.files,
        );
        frame.rescope = self.classified.rescope;
        frame.overflow = self.classified.overflow;
        frame.effects = self.effects;
        frame
    }
}

/// Tell `step` at the ring's tip and move the watch root over it. The caller
/// holds the workspace write flock and checked [`Step::starts_at`] in the same
/// hold of the ring. In memory alone: O(movers).
pub fn publish(
    ring: &mut RootRing,
    watch: &mut WatchState,
    step: &Step,
    minted: Minted,
) -> (DeltaFrame, Retired) {
    let frame = minted.payload.frame(ring.allocate_seq(), step);
    let mut retired = watch.clear_debt(step.moved.keys().map(String::as_str));
    retired.0.extend(watch.take(step, minted.after).0);
    ring.advance(frame.clone());
    (frame, retired)
}

/// Number `step` at the ring's tip, move the watch root over it and leave its
/// frame to [`fill`]. The caller holds what [`publish`]'s does.
///
/// Ownership of any hook debt on `step.moved` transfers into `step.held`, so
/// `watch.debt` is cleared for those paths to preserve single-owner debt
/// accounting (P1 #2).
pub fn reserve(ring: &mut RootRing, watch: &mut WatchState, step: &Step) -> (u64, Retired) {
    let mut retired = watch.clear_debt(step.moved.keys().map(String::as_str));
    retired
        .0
        .extend(watch.take(step, fs::PreparedBaseline::default()).0);
    let seq = ring.reserve(step.root_before.clone(), step.root_after.clone());
    (seq, retired)
}

/// Advance the watch root over `step` when nobody reads this ring (Row C):
/// skips keeping an open place or old bodies and marks `ring` evicted through
/// the new `seq`.
pub fn skip(ring: &mut RootRing, watch: &mut WatchState, step: &Step) -> (u64, Retired) {
    let mut retired = watch.take(step, fs::PreparedBaseline::default());
    if !watch.debt.is_empty() {
        for (_, body) in std::mem::take(&mut watch.debt) {
            retired.0.push(body);
        }
        watch.debt_epoch = watch.debt_epoch.wrapping_add(1);
    }
    let seq = ring.skip_unread();
    (seq, retired)
}

/// Tell a numbered step in its place. `false` when that place is past the
/// ring's history. No flock is needed: the order was fixed by [`reserve`].
/// `new_ver`: the body version stamped on every rebased step and watch entry.
/// `later_steps`: open holes after `seq`; unfed paths already owned by a later
/// open hole stay on that hole's `step.held` instead of re-entering `watch.debt`
/// (P1 #2), and evicted/skipped fills (`!told`) record no debt (P2 #2).
pub fn fill(
    ring: &mut RootRing,
    watch: &mut WatchState,
    seq: u64,
    step: &Step,
    minted: Minted,
    new_ver: u64,
    later_steps: &[std::sync::Arc<Step>],
) -> (bool, Retired) {
    let Minted {
        payload,
        after,
        unfed,
    } = minted;
    let told = ring.fill(payload.frame(seq, step));
    let mut retired = watch.clear_debt(
        step.moved
            .keys()
            .filter(|path| !told || !unfed.contains(*path))
            .map(String::as_str),
    );
    if told {
        for path in &unfed {
            if !later_steps.iter().any(|later| later.moves_path(path))
                && !watch.debt.contains_key(path)
                && step
                    .moved
                    .get(path)
                    .and_then(|moved| moved.after)
                    .is_some_and(|after| watch.behind.get(path) == Some(&after))
                && watch
                    .scope
                    .as_ref()
                    .is_some_and(|scope| scope.domain.contains(std::path::Path::new(path)))
                && step.held_ver.get(path) == Some(&watch.entry_ver(path))
            {
                let mut single = fs::PreparedBaseline::default();
                single.share(&step.held, path);
                if single.identity(path).is_some() {
                    watch.debt.insert(path.clone(), single);
                    watch.debt_epoch = watch.debt_epoch.wrapping_add(1);
                }
            }
        }
    }
    retired.0.extend(watch.rebase(step, &after, new_ver).0);
    retired.0.extend(watch.absorb(after).0);
    (told, retired)
}

/// Priming's unlocked half (merkle-spec §6.7, the watch plane): every
/// member's bytes with its leaf digest, taken with no flock held — read from
/// disk ([`PrimeSnapshot::take`]) or already held by the host
/// ([`PrimeSnapshot::held`]). It carries
/// no root, by construction: taken unlocked it can see a batch mid-landing,
/// and the fold of a torn state is a root no door committed. [`prime`] reuses
/// only its bytes, each verified against the flock-held memo leaf.
#[derive(Debug)]
pub struct PrimeSnapshot {
    members: fs::PreparedBaseline,
    retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
}

impl PrimeSnapshot {
    /// Read the hash domain ([`fs::domain_snapshot_with_leaves`]) and drop
    /// its fold here, so the root can reach nothing downstream.
    ///
    /// # Errors
    /// Wire `io_error` when the walk or a read fails.
    pub fn take(ws_root: &fs::WorkspaceRoot) -> Result<Self, Box<ErrorBody>> {
        Self::capture(ws_root, None)
    }

    /// Prepare baseline backing and storage outside the write flock, using
    /// the same provider as the watch that will adopt the snapshot.
    ///
    /// # Errors
    /// Walking, reading, or preparing required retention fails.
    pub fn take_with_retention(
        ws_root: &fs::WorkspaceRoot,
        retention: std::sync::Arc<dyn model::bytes::ByteRetention>,
    ) -> Result<Self, Box<ErrorBody>> {
        Self::capture(ws_root, Some(retention))
    }

    /// Members the host already holds, each under the digest of its own
    /// bytes: a resident generation's (merkle-spec §6.7). Nothing is read.
    /// `retention` is the provider the retained members belong to, `None`
    /// for members held in memory.
    #[must_use]
    pub fn held(
        members: fs::PreparedBaseline,
        retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
    ) -> Self {
        PrimeSnapshot { members, retention }
    }

    fn capture(
        ws_root: &fs::WorkspaceRoot,
        retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
    ) -> Result<Self, Box<ErrorBody>> {
        let Some(retention) = retention else {
            let (files, leaves, _) =
                fs::domain_snapshot_with_leaves(ws_root).map_err(|e| snapshot_error(&e))?;
            let members = files
                .into_iter()
                .filter_map(|(path, bytes)| {
                    let digest = *leaves.get(std::path::Path::new(&path))?;
                    Some((path, (bytes, digest)))
                })
                .collect();
            let members = fs::Watcher::new(ws_root.clone())
                .prepare_baseline(members)
                .map_err(|error| backing_error(&error))?;
            return Ok(PrimeSnapshot {
                members,
                retention: None,
            });
        };
        let preparer = fs::Watcher::with_retention(ws_root.clone(), retention.clone());
        let (members, ..) = capture_streamed(ws_root, &preparer)?;
        Ok(PrimeSnapshot {
            members,
            retention: Some(retention),
        })
    }
}

/// The hash domain prepared as `watcher`'s baseline one member at a time
/// ([`fs::domain_snapshot_streamed`]): each member's bytes go to its
/// retention provider before the next is read, so the capture never holds
/// the corpus's raw bytes. Returns the prepared members, the snapshot's fold
/// and its scope. Non-UTF-8 names fold but stay baseline-invisible, as in
/// [`crate::domain_snapshot`].
fn capture_streamed(
    ws_root: &fs::WorkspaceRoot,
    watcher: &fs::Watcher,
) -> Result<(fs::PreparedBaseline, Root, fs::domain::Scope), Box<ErrorBody>> {
    let mut members = fs::PreparedBaseline::default();
    let mut backing = None;
    let streamed = fs::domain_snapshot_streamed(ws_root, |rel, bytes, digest| {
        let Some(path) = rel.to_str() else {
            return Ok(());
        };
        let one = BTreeMap::from([(path.to_owned(), (bytes, digest))]);
        match watcher.prepare_baseline(one) {
            Ok(prepared) => {
                members.extend(prepared);
                Ok(())
            }
            Err(error) => {
                let refusal = std::io::Error::new(error.kind(), error.to_string());
                backing = Some(error);
                Err(refusal)
            }
        }
    });
    match (streamed, backing) {
        (Ok((root, scope)), _) => Ok((members, Root(root.0), scope)),
        (Err(_), Some(error)) => Err(backing_error(&error)),
        (Err(error), None) => Err(snapshot_error(&error)),
    }
}

fn snapshot_error(e: &std::io::Error) -> Box<ErrorBody> {
    let mut err = ErrorBody::new(wire::ErrorCode::IoError);
    err.cause = Some(e.to_string());
    Box::new(err)
}

/// Priming off the resident memo (merkle-spec §6.7, the watch plane). The
/// caller holds the workspace write flock and has just taken `seen` from the
/// shared memo. The baseline is built from its leaf view: matching prepared
/// descriptors stay in their existing map, movers are
/// re-read and verified against their leaves, and candidates absent from the
/// memo are discarded. A snapshot captured for a different retention provider
/// is rebound from its selected, verified bytes before publication. The baseline's root
/// and scope are the observation's; nothing is emitted (the epoch's baseline, as in
/// [`reconcile`]'s priming arm).
///
/// `Ok(false)`, with nothing changed, when a re-read races its leaf (the
/// file moved past it, or vanished) or the watch is already primed: the
/// caller falls back to [`reconcile`], the full snapshot under the flock.
///
/// # Errors
/// A re-read fails with anything but absence.
pub fn prime(
    ws_root: &fs::WorkspaceRoot,
    watch: &mut WatchState,
    snapshot: PrimeSnapshot,
    seen: &Observation,
) -> Result<bool, Box<ErrorBody>> {
    if watch.root.is_some() {
        return Ok(false);
    }
    let leaves = &seen.leaves;
    let PrimeSnapshot {
        mut members,
        retention,
    } = snapshot;
    let mut upserts = Vec::new();
    if !members.matches_leaves(leaves) {
        let diff = members.diff_leaves(leaves);
        members.retain_matching(leaves);
        for path in diff.added.iter().chain(&diff.changed) {
            let Some(bytes) = read_verified(ws_root, path, leaves.get(path).copied())? else {
                return Ok(false);
            };
            upserts.push((path.clone(), bytes));
        }
    }
    // Legacy callers may have captured with the default or another provider.
    // Rebind only selected exact bytes; never freshen them from a live path.
    if !watch.watcher.uses_retention(retention.as_ref()) {
        let bytes = members
            .into_bytes()
            .map_err(|error| backing_error(&error))?;
        members = watch
            .watcher
            .prepare_baseline(bytes)
            .map_err(|error| backing_error(&error))?;
    }
    let replacements = watch
        .watcher
        .prepare_snapshot(upserts)
        .map_err(|error| backing_error(&error))?;
    members.extend(replacements);
    let retired = watch.watcher.replace(members);
    watch.reset_versions();
    watch.root = Some(seen.root.clone());
    watch.scope = Some(seen.scope.clone());
    drop(retired);
    Ok(true)
}

/// Advance an already-primed watcher baseline silently to `seen`
/// without emitting a frame (wire-contract §A.3: a successor daemon whose
/// warm-beside baseline lags the resident's final committed root catches up to
/// that exact root before adopting). Reads bytes for movers only, each
/// verified against its leaf.
///
/// Returns `Ok(true)` when the baseline now sits at `seen`, or `Ok(false)`
/// when the watch is unprimed or a mover raced its leaf on disk.
///
/// # Errors
/// A mover read fails with anything but absence.
pub fn sync_silent(
    ws_root: &fs::WorkspaceRoot,
    watch: &mut WatchState,
    seen: &Observation,
) -> Result<bool, Box<ErrorBody>> {
    if watch.root.is_none() {
        return Ok(false);
    }
    let Some(step) = watch.step(seen) else {
        drop(watch.take_scope(&seen.scope));
        return Ok(true);
    };
    let Some(after) = read_step(ws_root, &step)? else {
        return Ok(false);
    };
    let after = step
        .prepare(ws_root, after)
        .map_err(|error| backing_error(&error))?;
    drop(watch.take(&step, after));
    Ok(true)
}

/// One mover's bytes, verified against the observed leaf. `Ok(None)` is the
/// mid-cycle race (vanished, or bytes past the observed digest); an error is
/// any other read failure.
fn read_verified(
    ws_root: &fs::WorkspaceRoot,
    path: &str,
    observed: Option<[u8; 32]>,
) -> Result<Option<Vec<u8>>, Box<ErrorBody>> {
    let bytes = match fs::read_regular_nonblock(&ws_root.0.join(path)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            err.cause = Some(format!("cannot read mover {path}: {e}"));
            return Err(Box::new(err));
        }
    };
    if observed != Some(model::leaf_digest(&bytes)) {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn backing_error(error: &std::io::Error) -> Box<ErrorBody> {
    let mut error_body = ErrorBody::new(wire::ErrorCode::IoError);
    error_body.cause = Some(format!("cannot retain or read watcher baseline: {error}"));
    Box::new(error_body)
}

/// § A.9 re-scope detection: did the effective domain configuration change
/// between the baselines? Compared as PARSED scope (config identity +
/// `Domain` semantics) — a prose-only config edit re-scopes nothing. The
/// cause is the config file whose change re-scoped the set: on a switch,
/// the file now in effect; on a removal, the departed one.
fn rescope_cause(before: Option<&fs::domain::Scope>, now: &fs::domain::Scope) -> Option<String> {
    let before = before?;
    if before.config != now.config {
        return now.config.or(before.config).map(str::to_string);
    }
    if before.domain != now.domain {
        return now.config.map(str::to_string);
    }
    None
}

/// The `rescope` a write door's own frame carries (§ A.9): `moved` is what the
/// commit's overlay did to the scope, `files` the rows the frame tells.
/// `unattested` counts the members the rules dropped, less those with a row.
/// `attested` is 0: a commit does not read what its rules admit, and the frame
/// that tells those files counts them. The cause's row moves to the front.
#[must_use]
pub fn door_rescope(moved: &fs::OverlayRescope, files: &mut [DeltaFile]) -> Option<Rescope> {
    let cause = rescope_cause(Some(&moved.before), &moved.now)?;
    ride_first(files, &cause);
    let told = |rel: &std::path::Path| {
        files
            .iter()
            .any(|file| std::path::Path::new(&file.path.0) == rel)
    };
    Some(Rescope {
        cause: Path(cause),
        unattested: moved.left.iter().filter(|rel| !told(rel)).count() as u64,
        attested: 0,
    })
}

/// Config-change-rides-first is law, not sort-order luck (§ A.9).
fn ride_first(files: &mut [DeltaFile], cause: &str) {
    if let Some(at) = files.iter().position(|file| file.path.0 == cause) {
        files[..=at].rotate_right(1);
    }
}

/// One classification's wire outcome: the (bounded) file rows plus the § A.9
/// batch summaries.
#[derive(Debug)]
struct Classified {
    files: Vec<DeltaFile>,
    rescope: Option<Rescope>,
    overflow: Option<Overflow>,
}

/// The reaction feeder on the external arm, through the same `wire-serve` leaf
/// the guarded write uses (`docs/laws.md` Law 3: one implementation; the host
/// shares the leaves, not the dispatch shell). The before/after documents are
/// already in hand, so the feeder reads nothing back from disk.
///
/// No actor: an edit made behind the engine's back has no acting caller, so
/// `actor` stays absent rather than invented (§7.1); with no response to carry
/// `armed` feedback, the reaction exists only on the frame.
///
/// Only modified files feed: a `Create`/`Remove` change has no document on its
/// absent side to derive from. A member with a non-UTF-8 side feeds nothing —
/// a hook matches parsed documents, and an unserved member has none (§52
/// degradation, module header). One whose new bytes a commit overwrote feeds the
/// bytes the commit left. One whose bytes only an outside hand took feeds
/// nothing: the baseline still holds its old body, and the step that tells the
/// taking compares with that.
fn external_effects(
    ws_root: &fs::WorkspaceRoot,
    changes: &fs::WatchChanges,
    unseen: &Unseen,
) -> Vec<wire::EffectEnvelope> {
    if changes.modified.is_empty() {
        return Vec::new();
    }
    let mut batch = crate::armed_disk::ArmedBatch::new(ws_root);
    if batch.never_armed() {
        return Vec::new();
    }
    let mut effects = Vec::new();
    for (path, before, after) in &changes.modified {
        let after = match unseen.committed.get(path) {
            Some(committed) if unseen.after.contains(path) => committed,
            _ if unseen.after.contains(path) => continue,
            _ => after,
        };
        if unseen.before.contains(path) && (before.is_empty() || before == after) {
            continue;
        }
        // Resolve the armed law for `path` BEFORE parsing markdown so workspaces
        // with no `Mode::Armed` hooks governing `path` skip all document parsing.
        // A reaction never fails the world: faults ride the frame as `ArmedFault`.
        effects.extend(crate::reaction::feed_landed_change_with_batch_bytes(
            &mut batch,
            path,
            before,
            after,
            policy::ChangeOp::Splice,
            None, // §7.1: no caller made this write — never invent one
        ));
    }
    effects
}

/// Byte-level classification → wire Delta file entries, path-deterministic
/// order (cause first under a re-scope), the ruled rename form applied
/// (module header), the § A.9 honesty laws applied at the one mint point.
/// Infallible: a non-UTF-8 member degrades to its rev-less entry (§52,
/// module header) instead of refusing the frame.
///
/// `watch_scope` is the scope of the baseline the changes are against, `scope`
/// the one in effect now: a re-scope between them, or one a door told before
/// the files it admitted were read (`watch_unread`), puts the entering paths
/// into the count. A side `unseen` names is told without its rev and nodes.
fn classify_to_wire(
    ws_root: &fs::WorkspaceRoot,
    changes: &fs::WatchChanges,
    unseen: &Unseen,
    watch_scope: Option<&fs::domain::Scope>,
    watch_unread: &[fs::domain::Scope],
    scope: &fs::domain::Scope,
) -> Classified {
    /// Rows of one side of the change set, by reference.
    type Rows<'a> = Vec<&'a (String, Vec<u8>)>;

    let cause = rescope_cause(watch_scope, scope);
    // Disk truth splits the removed list (§ A.9): a path with anything still
    // at it on disk left the ATTESTED SET; only a path gone from disk was
    // deleted. Probed, never inferred — `symlink_metadata` so a symlink now
    // squatting the path (itself outside the domain) still counts as present.
    let (gone, still): (Rows<'_>, Rows<'_>) = changes.removed.iter().partition(|(path, _)| {
        unseen.gone.contains(path) || ws_root.0.join(path).symlink_metadata().is_err()
    });

    // Every added path but the cause file entered the set under a re-scope;
    // otherwise those a door admitted earlier did.
    let (entered, mut added): (Rows<'_>, Rows<'_>) =
        changes.added.iter().partition(|(path, _)| match &cause {
            Some(cause) => path != cause,
            None => watch_unread
                .iter()
                .any(|prior| !prior.domain.contains(std::path::Path::new(path))),
        });
    let told_cause = cause.clone().or_else(|| {
        (!entered.is_empty())
            .then(|| {
                scope
                    .config
                    .or_else(|| watch_unread.iter().rev().find_map(|prior| prior.config))
                    .map(str::to_string)
            })
            .flatten()
    });

    let mut files = Vec::new();
    let mut rescope = told_cause.map(|c| Rescope {
        cause: Path(c),
        unattested: 0,
        attested: entered.len() as u64,
    });

    // Rename ruling, sharpened by § A.9: `renamed` asserts the origin LEFT
    // THE DISK, so only a disk-true removal may pair — and never under a
    // re-scope, nor with an entering path, which may have been on disk all
    // along: "renamed from" would be a guess.
    let mut gone = gone;
    if cause.is_none()
        && gone.len() == 1
        && added.len() == 1
        && gone[0].1 == added[0].1
        && !unseen.before.contains(&gone[0].0)
        && !unseen.after.contains(&added[0].0)
    {
        let (from_path, bytes) = gone[0];
        let (to_path, _) = added[0];
        // A poison rename stays a rename — byte equality needs no parse —
        // but mints no rev (§52: no spans/nodes served).
        let rev = doc_of(bytes).map(|doc| NodeRev(doc.root.node_rev.0));
        files.push(DeltaFile {
            path: Path(to_path.clone()),
            change: FileChange::Renamed,
            from_path: Some(Path(from_path.clone())),
            // Same bytes, same rev, both tenses; no node entries — content
            // unchanged (§7.1 never-duplicated posture).
            file_rev_before: rev.clone(),
            file_rev_after: rev,
            nodes: vec![],
        });
        gone.clear();
        added.clear();
    }

    // Disk-true deletes: emitted as themselves, full facts.
    for (path, before) in gone {
        let doc = (!unseen.before.contains(path)).then(|| doc_of(before));
        files.push(match doc.flatten() {
            Some(doc) => {
                let fd = model::delta::file_delta(Some(&doc), None).expect("state changed");
                wire_map::project_file_delta(path, &fd)
            }
            None => degraded_entry(path, FileChange::Deleted),
        });
    }

    // Membership leaves: collapsed into the count under a re-scope,
    // per-file `unattested` rows otherwise (§ A.9).
    match &mut rescope {
        Some(summary) => summary.unattested = still.len() as u64,
        None => {
            for (path, before) in still {
                let mut entry = unattested_entry(path, before);
                if unseen.before.contains(path) {
                    entry.file_rev_before = None;
                }
                files.push(entry);
            }
        }
    }

    // Births, and under a re-scope the cause file's own row, which states a
    // disk fact and rides; the entering paths are in the count.
    for (path, after) in added {
        let doc = (!unseen.after.contains(path)).then(|| doc_of(after));
        files.push(match doc.flatten() {
            Some(doc) => {
                let fd = model::delta::file_delta(None, Some(&doc)).expect("state changed");
                wire_map::project_file_delta(path, &fd)
            }
            None => degraded_entry(path, FileChange::Created),
        });
    }

    files.extend(modified_entries(changes, unseen));
    files.sort_by(|a, b| a.path.0.cmp(&b.path.0));
    if let Some(summary) = &rescope {
        ride_first(&mut files, &summary.cause.0);
    }

    // § A.9's bound: the feed limits its own enumeration before any
    // transport layer can truncate it silently. Deterministic prefix rides;
    // the count is complete.
    let overflow = (files.len() > MAX_DELTA_FILES).then(|| {
        let dropped = (files.len() - MAX_DELTA_FILES) as u64;
        files.truncate(MAX_DELTA_FILES);
        Overflow { dropped }
    });

    Classified {
        files,
        rescope,
        overflow,
    }
}

/// The § A.9 `unattested` entry: the path left the attested set while its
/// file remains on disk. Departed rev kept when the departed bytes still
/// parse, no post-state rev (nothing attested exists to hash), no node grain
/// (no content changed — §7.1 never-duplicated posture).
fn unattested_entry(path: &str, before: &[u8]) -> DeltaFile {
    DeltaFile {
        path: Path(path.to_string()),
        change: FileChange::Unattested,
        from_path: None,
        file_rev_before: doc_of(before).map(|doc| NodeRev(doc.root.node_rev.0)),
        file_rev_after: None,
        nodes: vec![],
    }
}

/// Modified files: full change facts through the existing model mint points.
/// A member with a non-UTF-8 side keeps its entry but degrades it: the rev
/// survives on whichever side still parses, node grain is gone — node entries
/// need both sides, and the served tense is re-readable via `toc` (§7.1
/// never-duplicated posture). So does one whose new bytes are gone. One whose
/// old bytes are gone is compared with the last ones held, and says no rev for
/// the state a reader was told in between.
fn modified_entries(changes: &fs::WatchChanges, unseen: &Unseen) -> Vec<DeltaFile> {
    let mut out = Vec::new();
    for (path, before, after) in &changes.modified {
        let held = doc_of(before);
        let now = (!unseen.after.contains(path)).then(|| doc_of(after));
        let now = now.flatten();
        if unseen.before.contains(path) {
            let held = held.filter(|_| !before.is_empty());
            let nodes = held
                .as_ref()
                .zip(now.as_ref())
                .and_then(|(held, now)| model::delta::file_delta(Some(held), Some(now)));
            let mut entry = nodes.map_or_else(
                || degraded_entry(path, FileChange::Modified),
                |fd| wire_map::project_file_delta(path, &fd),
            );
            entry.file_rev_before = None;
            entry.file_rev_after = now.map(|doc| NodeRev(doc.root.node_rev.0));
            out.push(entry);
            continue;
        }
        match (held, now) {
            (Some(b), Some(a)) => {
                if let Some(fd) = model::delta::file_delta(Some(&b), Some(&a)) {
                    out.push(wire_map::project_file_delta(path, &fd));
                }
            }
            (b, a) => {
                let mut entry = degraded_entry(path, FileChange::Modified);
                entry.file_rev_before = b.map(|doc| NodeRev(doc.root.node_rev.0));
                entry.file_rev_after = a.map(|doc| NodeRev(doc.root.node_rev.0));
                out.push(entry);
            }
        }
    }
    out
}

/// The §52 degraded entry: the member changed on disk and its bytes already
/// moved the root, so the delta names it — but it serves no spans/nodes, so
/// the entry carries no revs and no node entries. A consumer asking for the
/// member itself gets the per-file `invalid_utf8` from the read doors.
fn degraded_entry(path: &str, change: FileChange) -> DeltaFile {
    DeltaFile {
        path: Path(path.to_string()),
        change,
        from_path: None,
        file_rev_before: None,
        file_rev_after: None,
        nodes: vec![],
    }
}

/// Parse one domain file's bytes, or `None` for a non-UTF-8 member (§52:
/// never lossy-decoded, never parsed — the caller degrades per-file).
fn doc_of(bytes: &[u8]) -> Option<model::Document> {
    let text = std::str::from_utf8(bytes).ok()?;
    let tree = syntax::parse(text);
    Some(model::build(text.to_string(), tree))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R9 row 12: `follow_written` absorbs the commit's written bytes directly
    /// even when an outside hand already overwrote the file on disk before
    /// `follow_written` ran; and `since` retains a prior commit's body by
    /// version provenance even when a second commit lags.
    #[test]
    fn follow_written_and_since_preserve_commit_body_by_version() {
        let (_dir, root) = scratch_root();
        let a_path = root.0.join("a.md");
        let v0 = b"# A\n\nv0\n";
        let v1 = b"# A\n\nv1\n";
        let v2 = b"# A\n\nv2\n";
        let v3 = b"# A\n\nv3\n";
        let v4 = b"# A\n\nv4\n";
        std::fs::write(&a_path, v0).unwrap();

        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        reconcile(&root, &mut ring, &mut watch).unwrap();
        let scope = watch.scope().unwrap().clone();

        // Reserve Step 1 (v0 -> v1).
        let seen1 = Observation {
            root: Root("b3:1".into()),
            leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
            scope: scope.clone(),
        };
        let step1 = watch.step(&seen1).unwrap();
        let (_, retired) = reserve(&mut ring, &mut watch, &step1);
        drop(retired);

        // Commit 1 (v1 -> v2) absorbed via follow_written while disk already has v4.
        std::fs::write(&a_path, v4).unwrap();
        let prepared_v2 = prepare_bodies(&root, None, vec![("a.md".into(), v2.to_vec())]);
        let retired = watch.follow_written(
            &root,
            BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v2)))]),
            prepared_v2,
            &scope,
            &Root("b3:2".into()),
        );
        drop(retired);
        assert_eq!(
            watch.watcher.entry_leaf("a.md"),
            Some(model::leaf_digest(v2)),
            "follow_written must absorb written bytes even if disk already moved to v4"
        );

        // Commit 2 (v2 -> v3) via bare `follow` (disk still has v4 so v3 lags):
        // watcher stays at v2 (from Commit 1, newer version than step1), behind=v3.
        let retired = watch.follow(
            &root,
            BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v3)))]),
            &scope,
            &Root("b3:3".into()),
        );
        drop(retired);
        let since = watch.since(&step1, &[], None);
        assert_eq!(
            since.committed.identity("a.md").map(|b| b.digest),
            Some(model::leaf_digest(v2)),
            "since must still surface Commit 1's body when Commit 2 lags"
        );
    }

    /// PR #657 R2 P1 #2 (2/4): `watch::fill` must not insert stale `watch.debt`
    /// for a path whose body was already committed (`follow_written`) or
    /// removed while the hole was minting off-lock.
    #[test]
    fn r2_p1_2_fill_does_not_record_stale_debt_after_commit_or_removal() {
        for remove in [false, true] {
            let (_dir, root) = scratch_root();
            let a_path = root.0.join("a.md");
            let v0 = b"# A\n\nv0\n";
            let v1 = b"# A\n\nv1\n";
            let v2 = b"# A\n\nv2\n";
            std::fs::write(&a_path, v0).unwrap();

            let mut ring = RootRing::new();
            let mut watch = WatchState::new(&root);
            reconcile(&root, &mut ring, &mut watch).unwrap();
            let scope = watch.scope().unwrap().clone();

            // Reserve Step 1 (`v0 -> v1`).
            let seen1 = Observation {
                root: Root("b3:1".into()),
                leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
                scope: scope.clone(),
            };
            let step1 = watch.step(&seen1).unwrap();
            let (seq, retired) = reserve(&mut ring, &mut watch, &step1);
            drop(retired);

            // Mint Step 1 while `a.md` is overtaken on disk and BEFORE the door
            // commits/removes, producing `unfed = {"a.md"}`.
            std::fs::write(&a_path, b"# A\n\novertaken\n").unwrap();
            let late = Late::read(&root, &step1, &Bodies::new(), None);
            let since_before_door = watch.since(&step1, &[], None);
            let minted = late.mint(&root, &step1, &since_before_door);
            assert!(
                minted.unfed.contains("a.md"),
                "precondition: minted marks a.md unfed"
            );

            // Before `fill` acquires `ring.state`, a door commits or removes `a.md`.
            if remove {
                let _ = std::fs::remove_file(&a_path);
                let retired = watch.follow_written(
                    &root,
                    BTreeMap::from([("a.md".into(), None)]),
                    fs::PreparedBaseline::default(),
                    &scope,
                    &Root("b3:2".into()),
                );
                drop(retired);
            } else {
                let prepared_v2 = prepare_bodies(&root, None, vec![("a.md".into(), v2.to_vec())]);
                let retired = watch.follow_written(
                    &root,
                    BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v2)))]),
                    prepared_v2,
                    &scope,
                    &Root("b3:2".into()),
                );
                drop(retired);
            }

            let new_ver = watch.bump_ver();
            let (told, retired) = fill(&mut ring, &mut watch, seq, &step1, minted, new_ver, &[]);
            drop(retired);
            assert!(told, "ring.fill succeeded");
            assert!(
                !watch.has_debt(),
                "watch::fill must not record stale debt after door {} (remove={remove})",
                if remove { "removal" } else { "commit" }
            );
        }
    }

    /// PR #692 R2 P1 #2 (3/3): `watch::fill` must check
    /// `watch.behind.get(path) == Some(&after)` (not just `contains_key`), so
    /// an unabsorbed `follow_written` (`behind[a.md] = leaf(v2)`) or
    /// `follow_blind` (`behind[a.md] = [0; 32]`) that left `entry_ver`
    /// unchanged never allows `fill` to insert stale `watch.debt`.
    #[test]
    fn pr692_r2_2_fill_does_not_record_debt_onto_unabsorbed_or_blind_behind() {
        for blind in [false, true] {
            let (_dir, root) = scratch_root();
            let a_path = root.0.join("a.md");
            let v0 = b"# A\n\nv0\n";
            let v1 = b"# A\n\nv1\n";
            let v2 = b"# A\n\nv2\n";
            std::fs::write(&a_path, v0).unwrap();

            let mut ring = RootRing::new();
            let mut watch = WatchState::new(&root);
            reconcile(&root, &mut ring, &mut watch).unwrap();
            let scope = watch.scope().unwrap().clone();

            // Reserve Step 1 (`v0 -> v1`).
            let seen1 = Observation {
                root: Root("b3:1".into()),
                leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
                scope: scope.clone(),
            };
            let step1 = watch.step(&seen1).unwrap();
            let (seq, retired) = reserve(&mut ring, &mut watch, &step1);
            drop(retired);

            // Mint Step 1 while `a.md` is overtaken on disk -> `unfed = {"a.md"}`.
            std::fs::write(&a_path, b"# A\n\novertaken\n").unwrap();
            let late = Late::read(&root, &step1, &Bodies::new(), None);
            let since_before_door = watch.since(&step1, &[], None);
            let minted = late.mint(&root, &step1, &since_before_door);
            assert!(
                minted.unfed.contains("a.md"),
                "precondition: minted marks a.md unfed"
            );

            // Before `fill`, a door commits without absorbing `a.md` into
            // `watcher` (`follow_blind` -> `[0; 32]`, or `follow_written`
            // whose written body was already overwritten on disk -> `leaf(v2)`
            // stays in `behind` without bumping `body_ver`).
            if blind {
                let files = vec![DeltaFile {
                    path: Path("a.md".into()),
                    change: FileChange::Modified,
                    from_path: None,
                    file_rev_before: None,
                    file_rev_after: None,
                    nodes: Vec::new(),
                }];
                let retired = watch.follow_blind(&files, false, &Root("b3:2".into()));
                drop(retired);
            } else {
                let retired = watch.follow_written(
                    &root,
                    BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v2)))]),
                    fs::PreparedBaseline::default(),
                    &scope,
                    &Root("b3:2".into()),
                );
                drop(retired);
            }

            let new_ver = watch.bump_ver();
            let (told, retired) = fill(&mut ring, &mut watch, seq, &step1, minted, new_ver, &[]);
            drop(retired);
            assert!(told, "ring.fill succeeded");
            assert!(
                !watch.has_debt(),
                "watch::fill must not insert debt when behind moved past step.moved.after (blind={blind})"
            );
        }
    }

    /// PR #692 R2 P1 #1 (3/3): `WatchState::take_scope` narrowing scope at an
    /// unchanged root must prune out-of-scope entries from `behind`, `debt`,
    /// and `watcher`.
    #[test]
    fn pr692_r2_1_take_scope_prunes_out_of_scope_behind_and_debt() {
        let (_dir, root) = scratch_root();
        let a_path = root.0.join("a.md");
        let v0 = b"# A\n\nv0\n";
        let v1 = b"# A\n\nv1\n";
        std::fs::write(&a_path, v0).unwrap();

        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        reconcile(&root, &mut ring, &mut watch).unwrap();
        let scope = watch.scope().unwrap().clone();

        let seen1 = Observation {
            root: Root("b3:1".into()),
            leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
            scope: scope.clone(),
        };
        let step1 = watch.step(&seen1).unwrap();
        let (seq, retired) = reserve(&mut ring, &mut watch, &step1);
        drop(retired);
        std::fs::write(&a_path, b"").unwrap();
        let late = Late::read(&root, &step1, &Bodies::new(), None);
        let since = watch.since(&step1, &[], None);
        let minted = late.mint(&root, &step1, &since);
        let new_ver = watch.bump_ver();
        let (_, retired) = fill(&mut ring, &mut watch, seq, &step1, minted, new_ver, &[]);
        drop(retired);
        assert!(watch.has_debt(), "precondition: a.md in watch.debt");

        // Narrow scope to ignore `a.md` at unchanged root.
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(
            root.0.join(fs::domain::DOMAIN_CONFIG_PATH),
            "---\nignore:\n  - \"a.md\"\n---\n# Domain\n",
        )
        .unwrap();
        let (_, _, narrow_scope) = fs::domain_snapshot_scoped(&root).unwrap();
        drop(watch.take_scope(&narrow_scope));

        assert!(
            !watch.has_debt(),
            "take_scope narrowing must prune out-of-scope debt"
        );
        assert!(
            watch.behind_leaf("a.md").is_none(),
            "take_scope narrowing must prune out-of-scope behind entry"
        );
    }

    /// R1 row 3 & R9 row 5: a commit that restores the old digest `v0`,
    /// followed by a second commit whose body lags, must not have its `v0`
    /// entry overwritten by `Step 1`'s rebase onto `v1`.
    #[test]
    fn rebase_by_version_does_not_overwrite_restored_old_digest() {
        let (_dir, root) = scratch_root();
        let a_path = root.0.join("a.md");
        let v0 = b"# A\n\nv0\n";
        let v1 = b"# A\n\nv1\n";
        let v2 = b"# A\n\nv2\n";
        let v3 = b"# A\n\nv3\n";
        std::fs::write(&a_path, v0).unwrap();

        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        reconcile(&root, &mut ring, &mut watch).unwrap();
        let scope = watch.scope().unwrap().clone();

        // Step 1: v0 -> v1 (reserved).
        let seen1 = Observation {
            root: Root("b3:1".into()),
            leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
            scope: scope.clone(),
        };
        let step1 = watch.step(&seen1).unwrap();
        let (seq1, retired) = reserve(&mut ring, &mut watch, &step1);
        drop(retired);

        // Commit 1 restores v0 (same digest as before Step 1, but a new version).
        let prepared_v0 = prepare_bodies(&root, None, vec![("a.md".into(), v0.to_vec())]);
        let retired = watch.follow_written(
            &root,
            BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v0)))]),
            prepared_v0,
            &scope,
            &Root("b3:2".into()),
        );
        drop(retired);

        // Commit 2 moves v0 -> v2, but disk is already v3 so v2 lags (watcher holds v0 at new ver).
        std::fs::write(&a_path, v3).unwrap();
        let retired = watch.follow(
            &root,
            BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v2)))]),
            &scope,
            &Root("b3:3".into()),
        );
        drop(retired);

        // Step 2: v2 -> v3 (built while watcher holds Commit 1's v0).
        let seen2 = Observation {
            root: Root("b3:4".into()),
            leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v3))]),
            scope: scope.clone(),
        };
        let mut step2 = watch.step(&seen2).unwrap();
        let (_, retired) = reserve(&mut ring, &mut watch, &step2);
        drop(retired);

        // Mint Step 1 with its own bytes v1 and fill it.
        let handed = prepare_bodies(&root, None, vec![("a.md".into(), v1.to_vec())]);
        let late = Late::read(&root, &step1, &Bodies::new(), Some(&handed));
        let since = watch.since(&step1, &[std::sync::Arc::new(step2.clone())], Some(&handed));
        let minted = late.mint(&root, &step1, &since);
        let new_ver = watch.bump_ver();
        step2.rebase(&step1, &minted, new_ver);
        let (_, retired) = fill(&mut ring, &mut watch, seq1, &step1, minted, new_ver, &[]);
        drop(retired);

        assert_eq!(
            step2.held.identity("a.md").map(|b| b.digest),
            Some(model::leaf_digest(v0)),
            "Step 2 must keep Commit 1's restored v0 rather than rebasing onto Step 1's v1"
        );
        assert_eq!(
            watch.watcher.entry_leaf("a.md"),
            Some(model::leaf_digest(v0)),
            "WatchState must keep Commit 1's restored v0 rather than rebasing onto Step 1's v1"
        );
    }

    /// PR #643 R2 P2: when `kept` already holds a step's exact `after` bytes,
    /// `Late::read` must not re-read/re-hash disk or mark the step `overtaken`.
    #[test]
    fn late_read_kept_hit_does_not_rehash_disk_or_mark_overtaken() {
        let (_dir, root) = scratch_root();
        let v0 = b"# A\n\nv0\n";
        let v1 = b"# A\n\nv1\n";
        let v2 = b"# A\n\nv2\n";
        let a_path = root.0.join("a.md");
        std::fs::write(&a_path, v0).unwrap();

        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        reconcile(&root, &mut ring, &mut watch).unwrap();
        let scope = watch.scope().unwrap().clone();

        let seen1 = Observation {
            root: Root("b3:1".into()),
            leaves: BTreeMap::from([("a.md".into(), model::leaf_digest(v1))]),
            scope,
        };
        let step1 = watch.step(&seen1).unwrap();
        let kept = Bodies::from([("a.md".into(), v1.to_vec())]);

        // Disk already moved past v1 (to v2) because the door overwrote it.
        std::fs::write(&a_path, v2).unwrap();
        let late = Late::read(&root, &step1, &kept, None);
        assert!(
            !late.overtaken(),
            "kept hit already holds exact after bytes and must not mark overtaken"
        );
        assert_eq!(late.after.get("a.md").map(Vec::as_slice), Some(&v1[..]));
    }

    /// A scratch workspace root for classification tests. Files the disk
    /// probe should find are written by the test; everything else is absent.
    fn scratch_root() -> (tempfile::TempDir, fs::WorkspaceRoot) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        (dir, root)
    }

    /// [`classify_to_wire`] against a baseline under the built-in scope, now
    /// under the config `text` states.
    fn classify(
        root: &fs::WorkspaceRoot,
        changes: &fs::WatchChanges,
        text: Option<&str>,
    ) -> Classified {
        let builtin = fs::domain::Scope::builtin();
        let scope = text.map_or_else(|| builtin.clone(), fs::domain::Scope::markdown);
        let unseen = Unseen::default();
        classify_to_wire(root, changes, &unseen, Some(&builtin), &[], &scope)
    }

    /// §52 inside ONE change set: the poison member degrades to its rev-less,
    /// node-less entry while the healthy sibling in the SAME batch keeps full
    /// node grain — degradation never leaks past the file.
    ///
    /// *Mutation:* restore `doc_of(...)?` — the whole batch refuses and the
    /// sibling's facts are lost with it.
    #[test]
    fn a_mixed_batch_degrades_only_the_poison_member() {
        let (_dir, root) = scratch_root();
        let changes = fs::WatchChanges {
            removed: vec![],
            added: vec![("poison.md".into(), b"# P\n\xff\xfe\n".to_vec())],
            modified: vec![(
                "plan.md".into(),
                b"# Goals\n\nship by August\n".to_vec(),
                b"# Goals\n\nship by September\n".to_vec(),
            )],
        };
        let files = classify(&root, &changes, None).files;
        assert_eq!(files.len(), 2, "both members are named: {files:?}");
        let poison = files.iter().find(|f| f.path.0 == "poison.md").unwrap();
        assert_eq!(poison.change, FileChange::Created);
        assert!(
            poison.file_rev_before.is_none()
                && poison.file_rev_after.is_none()
                && poison.nodes.is_empty(),
            "the unserved member carries no revs and no node grain: {poison:?}"
        );
        let plan = files.iter().find(|f| f.path.0 == "plan.md").unwrap();
        assert_eq!(plan.change, FileChange::Modified);
        assert!(
            plan.file_rev_after.is_some() && !plan.nodes.is_empty(),
            "the healthy sibling keeps full node grain: {plan:?}"
        );
    }

    /// A poison side on a MODIFIED member keeps the entry, keeps the rev of
    /// whichever side still parses, and drops node grain — node entries need
    /// both sides.
    #[test]
    fn a_poisoned_modification_keeps_the_parseable_side_rev() {
        let (_dir, root) = scratch_root();
        let changes = fs::WatchChanges {
            removed: vec![],
            added: vec![],
            modified: vec![(
                "plan.md".into(),
                b"# Goals\n\nship by August\n".to_vec(),
                b"# Goals\n\xff\xfe\n".to_vec(),
            )],
        };
        let files = classify(&root, &changes, None).files;
        assert_eq!(files.len(), 1, "{files:?}");
        let entry = &files[0];
        assert_eq!(entry.change, FileChange::Modified);
        assert!(
            entry.file_rev_before.is_some(),
            "the still-served tense keeps its rev: {entry:?}"
        );
        assert!(
            entry.file_rev_after.is_none() && entry.nodes.is_empty(),
            "the poison tense mints nothing: {entry:?}"
        );
    }

    // ------------------------------------------------------------------
    // § A.9 re-scope honesty (dogfood r3 f9)
    // ------------------------------------------------------------------

    /// f9's word defect at the file grain: a path that left the snapshot
    /// while its file REMAINS ON DISK left the attested set — it was not
    /// deleted. The row says `unattested`: departed rev kept, no post-state
    /// rev (nothing attested exists to hash), no node grain (no content
    /// changed).
    #[test]
    fn a_removed_path_still_on_disk_is_unattested_never_deleted() {
        let (_dir, root) = scratch_root();
        std::fs::write(root.0.join("kept.md"), b"# K\n").unwrap();
        let changes = fs::WatchChanges {
            removed: vec![("kept.md".into(), b"# K\n".to_vec())],
            added: vec![],
            modified: vec![],
        };
        let out = classify(&root, &changes, None);
        assert_eq!(out.files.len(), 1, "{:?}", out.files);
        let entry = &out.files[0];
        assert_eq!(
            entry.change,
            FileChange::Unattested,
            "the file is on disk — `deleted` would be false: {entry:?}"
        );
        assert!(
            entry.file_rev_before.is_some() && entry.file_rev_after.is_none(),
            "departed rev kept, no attested post-state: {entry:?}"
        );
        assert!(entry.nodes.is_empty(), "no content changed: {entry:?}");
        assert!(
            out.rescope.is_none(),
            "no config changed: {:?}",
            out.rescope
        );
    }

    /// The disk-true half stays exactly as it was: a removed path with
    /// nothing at it on disk is `deleted`.
    #[test]
    fn a_removed_path_gone_from_disk_stays_deleted() {
        let (_dir, root) = scratch_root();
        let changes = fs::WatchChanges {
            removed: vec![("gone.md".into(), b"# G\n".to_vec())],
            added: vec![],
            modified: vec![],
        };
        let out = classify(&root, &changes, None);
        assert_eq!(out.files.len(), 1, "{:?}", out.files);
        assert_eq!(out.files[0].change, FileChange::Deleted);
    }

    /// The rename ruling sharpened: `renamed` asserts the origin LEFT THE
    /// DISK. A still-on-disk origin (a membership leave) byte-equal to an
    /// added path is two facts — `unattested` + `created` — never one
    /// invented rename.
    #[test]
    fn a_still_on_disk_origin_never_pairs_as_renamed() {
        let (_dir, root) = scratch_root();
        std::fs::write(root.0.join("old.md"), b"# Same\n").unwrap();
        let changes = fs::WatchChanges {
            removed: vec![("old.md".into(), b"# Same\n".to_vec())],
            added: vec![("new.md".into(), b"# Same\n".to_vec())],
            modified: vec![],
        };
        let out = classify(&root, &changes, None);
        let kinds: Vec<_> = out
            .files
            .iter()
            .map(|f| (f.path.0.as_str(), f.change))
            .collect();
        assert!(
            !out.files.iter().any(|f| f.change == FileChange::Renamed),
            "a rename claims the origin is gone from disk — it is not: {kinds:?}"
        );
        assert_eq!(
            kinds,
            vec![
                ("new.md", FileChange::Created),
                ("old.md", FileChange::Unattested)
            ],
            "two facts, path-sorted"
        );
    }

    /// f9's flood defect: under a config-change cause the membership bulk
    /// COLLAPSES into the `rescope` counts. Rows that state disk-true or
    /// content facts still ride — the cause file's own row FIRST
    /// (config-change-rides-first is law, not sort-order luck), the true
    /// delete, the modification in full grain. No per-file row for any
    /// counted member.
    #[test]
    fn a_config_change_collapses_membership_into_one_rescope_summary() {
        let (_dir, root) = scratch_root();
        for kept in ["a.md", "b.md", "c.md"] {
            std::fs::write(root.0.join(kept), format!("# {kept}\n")).unwrap();
        }
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        let config = b"---\nignore:\n  - \"*.md\"\n---\n# Domain\n".to_vec();
        std::fs::write(root.0.join("meridian/domain.md"), &config).unwrap();
        std::fs::write(root.0.join("d.md"), b"# D\nnew\n").unwrap();
        let changes = fs::WatchChanges {
            removed: vec![
                ("a.md".into(), b"# a.md\n".to_vec()),
                ("b.md".into(), b"# b.md\n".to_vec()),
                ("c.md".into(), b"# c.md\n".to_vec()),
                ("gone.md".into(), b"# G\n".to_vec()),
            ],
            added: vec![
                ("meridian/domain.md".into(), config),
                ("entered.md".into(), b"# E\n".to_vec()),
            ],
            modified: vec![("d.md".into(), b"# D\n".to_vec(), b"# D\nnew\n".to_vec())],
        };
        let out = classify(
            &root,
            &changes,
            Some("---\nignore:\n  - \"*.md\"\n---\n# Domain\n"),
        );
        let rescope = out.rescope.expect("a config change mints the summary");
        assert_eq!(rescope.cause.0, "meridian/domain.md");
        assert_eq!(
            (rescope.unattested, rescope.attested),
            (3, 1),
            "a/b/c left the set on-disk; entered.md entered it: {rescope:?}"
        );
        let kinds: Vec<_> = out
            .files
            .iter()
            .map(|f| (f.path.0.as_str(), f.change))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("meridian/domain.md", FileChange::Created),
                ("d.md", FileChange::Modified),
                ("gone.md", FileChange::Deleted),
            ],
            "cause first, then path-sorted disk/content facts; no membership rows"
        );
    }

    /// § A.9's bound: rows past `MAX_DELTA_FILES` drop into the counted
    /// overflow marker at ASSEMBLY — before any transport layer can truncate
    /// the enumeration silently. Deterministic: the path-sorted prefix rides.
    #[test]
    fn a_batch_past_the_bound_drops_rows_and_counts_them() {
        let (_dir, root) = scratch_root();
        let removed: Vec<(String, Vec<u8>)> = (0..MAX_DELTA_FILES + 2)
            .map(|i| (format!("gone-{i:04}.md"), b"# G\n".to_vec()))
            .collect();
        let changes = fs::WatchChanges {
            removed,
            added: vec![],
            modified: vec![],
        };
        let out = classify(&root, &changes, None);
        assert_eq!(
            out.files.len(),
            MAX_DELTA_FILES,
            "the enumeration is bounded"
        );
        assert_eq!(
            out.overflow,
            Some(Overflow { dropped: 2 }),
            "dropped rows are counted, never silently absent"
        );
        assert_eq!(
            out.files[0].path.0, "gone-0000.md",
            "the path-sorted prefix rides"
        );
    }

    /// The storm end-to-end at the reconcile grain: a domain config landing
    /// on a live root emits ONE frame whose enumeration is the cause row,
    /// with the membership storm collapsed into the summary — never a
    /// 1,010-row `deleted` flood (dogfood r3 f9's live case).
    #[test]
    fn a_domain_config_landing_emits_one_rescope_frame_not_a_deleted_storm() {
        let (_dir, root) = scratch_root();
        std::fs::create_dir_all(root.0.join("notes")).unwrap();
        for i in 0..5 {
            std::fs::write(root.0.join(format!("notes/n{i}.md")), b"# N\n").unwrap();
        }
        std::fs::write(root.0.join("keep.md"), b"# Keep\n").unwrap();
        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        assert!(
            reconcile(&root, &mut ring, &mut watch)
                .expect("prime")
                .is_none(),
            "priming emits nothing"
        );
        std::fs::create_dir_all(root.0.join("meridian")).unwrap();
        std::fs::write(
            root.0.join("meridian/domain.md"),
            b"---\nignore:\n  - \"notes/**\"\n---\n# Domain\n",
        )
        .unwrap();
        let frame = reconcile(&root, &mut ring, &mut watch)
            .expect("reconcile")
            .expect("the config landing emits one frame");
        let rescope = frame
            .rescope
            .as_ref()
            .expect("the frame carries the summary");
        assert_eq!(rescope.cause.0, "meridian/domain.md");
        assert_eq!(
            (rescope.unattested, rescope.attested),
            (5, 0),
            "the five notes left the set and remain on disk: {rescope:?}"
        );
        let kinds: Vec<_> = frame
            .delta
            .files
            .iter()
            .map(|f| (f.path.0.as_str(), f.change))
            .collect();
        assert_eq!(
            kinds,
            vec![("meridian/domain.md", FileChange::Created)],
            "the cause row is the whole enumeration"
        );
        assert!(frame.overflow.is_none(), "one row cannot overflow");
        // The next cycle is quiet: baseline AND scope rebased together.
        assert!(
            reconcile(&root, &mut ring, &mut watch)
                .expect("quiet")
                .is_none(),
            "the re-scoped world is the new baseline"
        );
    }

    /// The memo-grain reconcile's input for the disk as it stands.
    fn observe(root: &fs::WorkspaceRoot) -> Observation {
        let (files, folded, scope) = fs::domain_snapshot_scoped(root).expect("snapshot");
        Observation {
            root: Root(folded.0),
            leaves: files
                .iter()
                .map(|(path, bytes)| (path.clone(), model::leaf_digest(bytes)))
                .collect(),
            scope,
        }
    }

    /// The race arm: a tip at the disk root is not enough to sync silently.
    /// A commit whose door could not settle a pending external edit (its
    /// writer still mid-write) records a frame that starts past the
    /// baseline. Nothing told the edit between them, so reconcile tells it.
    ///
    /// *Mutation:* sync whenever the tip equals the disk root — the edit to
    /// `other.md` is never told.
    #[test]
    fn a_tip_that_does_not_chain_from_the_baseline_is_told_as_external() {
        let (_dir, root) = scratch_root();
        std::fs::write(root.0.join("plan.md"), b"# Plan\n\nseed\n").unwrap();
        std::fs::write(root.0.join("other.md"), b"# Other\n\nseed\n").unwrap();
        let mut ring = RootRing::new();
        let mut watch = WatchState::new(&root);
        let seen = observe(&root);
        assert!(
            reconcile_delta(&root, &mut ring, &mut watch, &seen)
                .expect("prime")
                .is_none(),
            "priming emits nothing"
        );

        std::fs::write(root.0.join("other.md"), b"# Other\n\nexternal\n").unwrap();
        let edited = observe(&root).root;
        std::fs::write(root.0.join("plan.md"), b"# Plan\n\ncommitted\n").unwrap();
        let seen = observe(&root);
        let seq = ring.allocate_seq();
        ring.advance(crate::write::assemble_delta(
            seq,
            edited,
            seen.root.clone(),
            Some("agent:writer".into()),
            None,
            vec![],
        ));

        let frame = reconcile_delta(&root, &mut ring, &mut watch, &seen)
            .expect("reconcile")
            .expect("the edit the commit's door missed is told");
        let paths: Vec<_> = frame
            .delta
            .files
            .iter()
            .map(|f| f.path.0.as_str())
            .collect();
        assert!(paths.contains(&"other.md"), "{paths:?}");
        assert!(frame.delta.actor.is_none(), "{frame:?}");
        assert_eq!(frame.delta.root_after, seen.root);
    }
}

#[cfg(test)]
mod retained_tests;
