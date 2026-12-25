//! External-change classifier, shared by the serving host.
//! `WatchState` tracks the world at ring tip; each reconcile is three-way:
//!
//! - snapshot root == watch root → nothing;
//! - the ring's frames chain from the watch root to a tip at the snapshot
//!   root ([`RootRing::chains`]) → internal: sync silently (the commits
//!   already told every step);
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
//! **The baseline follows the ring.** The registry keeps the watch root equal
//! to the ring tip whenever a commit releases the write flock: a write door
//! reconciles before its bytes land, so a pending external change is told in
//! its own frame ahead of the commit's, and the recorded commit moves the
//! baseline onto its `root_after`. The one degrade is a race with an external
//! writer still mid-write: the baseline holds, the chain check above refuses
//! the silent sync, and the change is told as external — a file may be told
//! twice, never not at all.
//!
//! Shared here: the three-way disposition, the rename ruling, the wire
//! projection. Host driver: the registry, on its subscription detection cycle.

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
    /// Validated silent-catchup credit `(from, to)` recorded when an
    /// out-of-order staged prefix committed behind chained internal writes
    /// (`from -> ... -> to` already emitted onto the ring before the staged
    /// external frame was appended). Extended in place by subsequent chained
    /// internal commits and cleared on any baseline advance or unchained commit.
    silent_credit: Option<(Root, Root)>,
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
            silent_credit,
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
            .saturating_add(silent_credit.as_ref().map_or(0, |(from, to)| {
                from.0.capacity().saturating_add(to.0.capacity())
            }))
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
            silent_credit: None,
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
            silent_credit: None,
        }
    }

    /// Is the transition `from -> to` already told by internal frames — either
    /// directly chained to the current ring tip, or covered by a validated
    /// silent-catchup credit?
    #[must_use]
    fn is_silent(&self, ring: &RootRing, from: &Root, to: &Root) -> bool {
        ring.chains(from, to)
            || self
                .silent_credit
                .as_ref()
                .is_some_and(|(c_from, c_to)| c_from == from && c_to == to)
    }

    /// Is `from -> mid` silent given the ring currently stands at `memo_root`
    /// (either `mid == memo_root`, or internal writes chained
    /// `mid -> ... -> memo_root` while staging ran unlocked)?
    #[must_use]
    fn is_silent_prefix(&self, ring: &RootRing, from: &Root, mid: &Root, memo_root: &Root) -> bool {
        if mid == memo_root {
            return self.is_silent(ring, from, mid);
        }
        ring.chains_through(from, mid, memo_root)
            || self.silent_credit.as_ref().is_some_and(|(c_from, c_to)| {
                c_from == from
                    && (c_to == mid || (c_to == memo_root && ring.chains(mid, memo_root)))
            })
    }

    /// Advance or clear the silent-catchup credit when an internal write door
    /// commits a frame (`root_before -> root_after`) onto the ring.
    pub fn note_internal_commit(&mut self, root_before: &Root, root_after: &Root) {
        if let Some((from, tip)) = &mut self.silent_credit {
            if tip == root_before && from != root_after {
                *tip = root_after.clone();
            } else {
                self.silent_credit = None;
            }
        }
    }

    /// Clear any pending silent-catchup credit (e.g., once the observed memo
    /// matches `watch.root` again after an external revert, or diverges onto an
    /// unchained external root).
    pub fn clear_silent_credit(&mut self) {
        self.silent_credit = None;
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
    fn take_scope(&mut self, scope: &fs::domain::Scope) {
        if let Some(before) = self.scope.replace(scope.clone())
            && before != *scope
        {
            self.rescopes += 1;
            if !self.unread.contains(&before) {
                self.unread.push(before);
            }
        }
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
    pub leaves: std::collections::BTreeMap<String, [u8; 32]>,
    /// The config file in effect and its rules.
    pub scope: fs::domain::Scope,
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
///
/// # Panics
/// If the watcher's baseline is unset on the arm that classifies against it —
/// unreachable by construction: that arm is guarded by `watch.root` being
/// `Some`.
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
        watch.root = Some(disk_root);
        watch.scope = Some(scope);
        drop(retired);
        return Ok(None);
    }
    let (files, folded, scope) =
        fs::domain_snapshot_scoped(ws_root).map_err(|e| snapshot_error(&e))?;
    let disk_root = Root(folded.0);
    match &watch.root {
        // Priming: the epoch's baseline is the first successful snapshot.
        None => {
            let prepared = watch
                .watcher
                .prepare_snapshot(files)
                .map_err(|error| backing_error(&error))?;
            let retired = watch.watcher.replace(prepared);
            watch.root = Some(disk_root);
            watch.scope = Some(scope);
            drop(retired);
            Ok(None)
        }
        // A full snapshot: nothing a door admitted is left unread.
        Some(r) if *r == disk_root => {
            watch.scope = Some(scope);
            watch.unread = Vec::new();
            watch.silent_credit = None;
            Ok(None)
        }
        // Internal commits moved the world — every step already emitted; sync
        // silent. The scope refreshes with the baseline: a face write that
        // re-scoped the domain must not be re-claimed as a cause by the NEXT
        // external batch.
        Some(r) if watch.is_silent(ring, r, &disk_root) => {
            let prepared = watch
                .watcher
                .prepare_snapshot(files)
                .map_err(|error| backing_error(&error))?;
            let retired = watch.watcher.replace(prepared);
            watch.root = Some(disk_root);
            watch.scope = Some(scope);
            watch.unread = Vec::new();
            watch.silent_credit = None;
            drop(retired);
            Ok(None)
        }
        Some(watch_root) => {
            let changes = watch
                .watcher
                .classify(&files)
                .map_err(|error| backing_error(&error))?
                .expect("primed: watch.root is Some");
            let classified = classify_to_wire(ws_root, &changes, watch, &scope);
            let prepared = watch
                .watcher
                .prepare_snapshot(files)
                .map_err(|error| backing_error(&error))?;
            // The one production DeltaFrame constructor (§7.3), shared with the
            // commit path. `allocate_seq` rather than `seq() + 1`: the write
            // path can hold an allocation whose frame has not landed yet, and
            // the tip cannot see it.
            let mut frame = crate::write::assemble_delta(
                ring.allocate_seq(),
                watch_root.clone(),
                disk_root.clone(),
                None, // §7.1: actor ABSENT — never invented
                None, // §7.1: now ABSENT — never invented
                classified.files,
            );
            frame.rescope = classified.rescope;
            frame.overflow = classified.overflow;
            frame.effects = external_effects(ws_root, &changes);
            let retired = watch.watcher.replace(prepared);
            watch.root = Some(disk_root);
            watch.scope = Some(scope);
            watch.unread = Vec::new();
            watch.silent_credit = None;
            ring.advance(frame.clone());
            drop(retired);
            Ok(Some(frame))
        }
    }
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
///
/// # Panics
/// If the watcher's baseline is unset past the priming arm — unreachable by
/// construction: the arm that diffs is guarded by `watch.root` being `Some`,
/// and the two are set in the same act.
pub fn reconcile_delta(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    seen: &Observation,
) -> Result<Option<DeltaFrame>, Box<ErrorBody>> {
    let Some(watch_root) = watch.root.clone() else {
        return reconcile(ws_root, ring, watch);
    };
    if watch_root == seen.root {
        watch.take_scope(&seen.scope);
        watch.silent_credit = None;
        return Ok(None);
    }
    let diff = watch
        .watcher
        .diff_leaves(&seen.leaves)
        .expect("primed: watch.root is Some");
    reconcile_diff(
        ws_root,
        ring,
        watch,
        watch_root,
        &diff,
        &|path| seen.leaves.get(path).copied(),
        &seen.scope,
        &seen.root,
    )
}

/// [`reconcile_delta`] when the caller can name every path whose leaf may
/// differ from the baseline (merkle-spec §6.1, the overlay journal): `moved`
/// carries each with its leaf now, `None` for a path that is no longer a
/// member, and `disk_root` folds the baseline's leaf set with those paths
/// replaced, under `scope`. Same classification, same frames, same baseline; the cost
/// follows `moved`, not the corpus. An unprimed watch stays unprimed and
/// tells nothing.
///
/// # Errors
/// As [`reconcile_delta`].
///
/// # Panics
/// As [`reconcile_delta`]: unreachable by construction.
pub fn reconcile_moved(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    moved: &std::collections::BTreeMap<String, Option<[u8; 32]>>,
    scope: &fs::domain::Scope,
    disk_root: &Root,
) -> Result<Option<DeltaFrame>, Box<ErrorBody>> {
    let Some(watch_root) = watch.root.clone() else {
        return Ok(None);
    };
    if watch_root == *disk_root {
        watch.take_scope(scope);
        watch.silent_credit = None;
        return Ok(None);
    }
    let diff = watch
        .watcher
        .diff_moved(moved)
        .expect("primed: watch.root is Some");
    reconcile_diff(
        ws_root,
        ring,
        watch,
        watch_root,
        &diff,
        &|path| moved.get(path).copied().flatten(),
        scope,
        disk_root,
    )
}

/// Outcome of [`reconcile_delta_bounded`]: either the reconcile completed
/// within the caller's mover and byte budget (emitting `Some(frame)` or syncing
/// silently), or it exceeded the budget and was deferred so the caller can
/// release `.meridian/write.lock` immediately and let the detector handle the
/// bulk change off the write lock.
#[derive(Debug)]
pub enum BoundedReconcile {
    Applied(Option<Box<DeltaFrame>>),
    Deferred,
}

/// [`reconcile_delta`] bounded by `max_movers` and `max_bytes`: intended for
/// write-door settle (`WorkspaceRing::settle`) and small inline race fallbacks
/// under `.meridian/write.lock`.
///
/// If the diff contains more than `max_movers` paths, or the verified disk
/// bytes read for added/changed movers exceed `max_bytes`, returns
/// `Ok(BoundedReconcile::Deferred)` without touching `RawStore`, classification,
/// or reaction hooks, leaving the baseline intact for the detector.
///
/// # Errors
/// As [`reconcile_delta`].
///
/// # Panics
/// As [`reconcile_delta`].
pub fn reconcile_delta_bounded(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    seen: &Observation,
    max_movers: usize,
    max_bytes: usize,
) -> Result<BoundedReconcile, Box<ErrorBody>> {
    let Some(watch_root) = watch.root.clone() else {
        return reconcile(ws_root, ring, watch)
            .map(|frame| BoundedReconcile::Applied(frame.map(Box::new)));
    };
    if watch_root == seen.root {
        watch.take_scope(&seen.scope);
        watch.silent_credit = None;
        return Ok(BoundedReconcile::Applied(None));
    }
    if !watch.is_silent(ring, &watch_root, &seen.root) {
        watch.silent_credit = None;
    }
    let diff = watch
        .watcher
        .diff_leaves(&seen.leaves)
        .expect("primed: watch.root is Some");
    let movers = diff.added.len() + diff.changed.len() + diff.removed.len();
    if movers > max_movers {
        return Ok(BoundedReconcile::Deferred);
    }
    reconcile_diff_inner(
        ws_root,
        ring,
        watch,
        watch_root,
        &diff,
        &|path| seen.leaves.get(path).copied(),
        &seen.scope,
        &seen.root,
        Some(max_bytes),
    )
}

/// Snapshot taken under a brief `ring.state` lock (zero disk I/O) for
/// [`stage_reconcile_unlocked`].
#[derive(Debug)]
pub struct StagePlan {
    watch_root: Root,
    watch_scope: Option<fs::domain::Scope>,
    watch_unread: Vec<fs::domain::Scope>,
    watch_rescopes: u64,
    silent: bool,
    diff: fs::LeafDiff,
    baseline_handles: fs::PreparedBaseline,
    retention: Option<std::sync::Arc<dyn model::bytes::ByteRetention>>,
    disk_root: Root,
    scope: fs::domain::Scope,
}

/// Pre-classified external frame payload prepared unlocked in
/// [`stage_reconcile_unlocked`], awaiting only `seq` allocation under the write
/// flock in [`commit_staged_reconcile`].
#[derive(Debug)]
struct StagedPayload {
    files: Vec<DeltaFile>,
    rescope: Option<Rescope>,
    overflow: Option<Overflow>,
    effects: Vec<wire::EffectEnvelope>,
}

/// Complete reconcile work staged completely OFF `.meridian/write.lock` and
/// `ring.state`: verified disk reads, `RawStore` retention writes, wire
/// classification, and reaction hook evaluation are all finished. Committing
/// under the flock is an O(movers) in-memory map update.
#[derive(Debug)]
pub struct StagedReconcile {
    watch_root: Root,
    watch_scope: Option<fs::domain::Scope>,
    watch_unread: Vec<fs::domain::Scope>,
    watch_rescopes: u64,
    disk_root: Root,
    scope: fs::domain::Scope,
    silent: bool,
    removed: Vec<String>,
    prepared: fs::PreparedBaseline,
    payload: Option<StagedPayload>,
}

impl StagedReconcile {
    /// The observation root this staged reconcile advances to.
    #[must_use]
    pub fn disk_root(&self) -> &Root {
        &self.disk_root
    }

    /// The observation scope this staged reconcile advances to.
    #[must_use]
    pub fn scope(&self) -> &fs::domain::Scope {
        &self.scope
    }
}

/// Result of [`commit_staged_reconcile`] under `.meridian/write.lock` + `ring.state`.
#[derive(Debug)]
pub enum CommitStaged {
    /// Watch state matched the staged baseline; committed in O(movers).
    /// Drop `retired` AFTER releasing `ring.state` and `.meridian/write.lock`.
    Committed {
        frame: Option<Box<DeltaFrame>>,
        retired: fs::PreparedBaseline,
    },
    /// Watch state or ring chain moved while staging unlocked; nothing committed.
    /// Returned so the caller drops `StagedReconcile` (and any retained
    /// `RawStore` handles) AFTER releasing `ring.state` and `.meridian/write.lock`.
    Raced(Box<StagedReconcile>),
}

/// Step 1 of unlocked reconcile staging (under a brief `ring.state` lock, zero
/// disk I/O): diff the baseline against `seen` and clone only the lightweight
/// baseline entry handles needed for changed/removed members. Returns `None` if
/// unprimed or already at `seen.root`.
#[must_use]
pub fn plan_reconcile_stage(
    ring: &RootRing,
    watch: &WatchState,
    seen: &Observation,
) -> Option<StagePlan> {
    let watch_root = watch.root.clone()?;
    if watch_root == seen.root {
        return None;
    }
    let diff = watch.watcher.diff_leaves(&seen.leaves)?;
    let silent = watch.is_silent(ring, &watch_root, &seen.root);
    let baseline_handles = if silent {
        fs::PreparedBaseline::default()
    } else {
        watch.watcher.clone_entries(
            diff.changed
                .iter()
                .chain(diff.removed.iter())
                .map(String::as_str),
        )
    };
    Some(StagePlan {
        watch_root,
        watch_scope: watch.scope.clone(),
        watch_unread: watch.unread.clone(),
        watch_rescopes: watch.rescopes,
        silent,
        diff,
        baseline_handles,
        retention: watch.watcher.retention().cloned(),
        disk_root: seen.root.clone(),
        scope: seen.scope.clone(),
    })
}

/// Step 2 of unlocked reconcile staging (NO `.meridian/write.lock`, NO
/// `ring.state`, NO `DomainCache` lock): perform all verified disk reads,
/// baseline byte pins, `RawStore` retention writes, wire classification, and
/// batched armed reaction hook evaluation.
///
/// Returns `Ok(None)` on a mid-cycle disk race (a mover's re-read disagreed
/// with its leaf digest or vanished).
///
/// # Errors
/// A mover read, baseline pin, or retention write fails.
///
/// # Panics
/// If a changed or removed path from `plan.diff` is absent from
/// `plan.baseline_handles` — unreachable by construction when `plan` came from
/// [`plan_reconcile_stage`].
pub fn stage_reconcile_unlocked(
    ws_root: &fs::WorkspaceRoot,
    plan: StagePlan,
    leaves: &std::collections::BTreeMap<String, [u8; 32]>,
) -> Result<Option<StagedReconcile>, Box<ErrorBody>> {
    let mut changes = fs::WatchChanges::default();
    let mut upserts: Vec<(String, Vec<u8>)> =
        Vec::with_capacity(plan.diff.added.len() + plan.diff.changed.len());
    for path in &plan.diff.added {
        let Some(bytes) = read_verified(ws_root, path, leaves.get(path).copied())? else {
            return Ok(None);
        };
        if !plan.silent {
            changes.added.push((path.clone(), bytes.clone()));
        }
        upserts.push((path.clone(), bytes));
    }
    for path in &plan.diff.changed {
        let before = if plan.silent {
            None
        } else {
            Some(
                plan.baseline_handles
                    .pin_bytes(path)
                    .map_err(|error| backing_error(&error))?
                    .expect("a changed path is a baseline entry")
                    .bytes()
                    .to_vec(),
            )
        };
        let Some(after) = read_verified(ws_root, path, leaves.get(path).copied())? else {
            return Ok(None);
        };
        if let Some(before) = before {
            changes.modified.push((path.clone(), before, after.clone()));
        }
        upserts.push((path.clone(), after));
    }
    if !plan.silent {
        for path in &plan.diff.removed {
            let before = plan
                .baseline_handles
                .pin_bytes(path)
                .map_err(|error| backing_error(&error))?
                .expect("a removed path is a baseline entry")
                .bytes()
                .to_vec();
            changes.removed.push((path.clone(), before));
        }
    }
    let staging_watcher = plan.retention.map_or_else(
        || fs::Watcher::new(ws_root.clone()),
        |ret| fs::Watcher::with_retention(ws_root.clone(), ret),
    );
    let prepared = staging_watcher
        .prepare_snapshot(upserts)
        .map_err(|error| backing_error(&error))?;
    let payload = if plan.silent {
        None
    } else {
        let classified = classify_to_wire_scopes(
            ws_root,
            &changes,
            plan.watch_scope.as_ref(),
            &plan.watch_unread,
            &plan.scope,
        );
        let effects = external_effects(ws_root, &changes);
        Some(StagedPayload {
            files: classified.files,
            rescope: classified.rescope,
            overflow: classified.overflow,
            effects,
        })
    };
    Ok(Some(StagedReconcile {
        watch_root: plan.watch_root,
        watch_scope: plan.watch_scope,
        watch_unread: plan.watch_unread,
        watch_rescopes: plan.watch_rescopes,
        disk_root: plan.disk_root,
        scope: plan.scope,
        silent: plan.silent,
        removed: plan.diff.removed,
        prepared,
        payload,
    }))
}

/// Step 3 of unlocked reconcile staging (under `.meridian/write.lock` and
/// `ring.state`): verify the watch baseline did not move since
/// [`plan_reconcile_stage`], then commit in O(movers) with zero disk I/O.
#[must_use]
pub fn commit_staged_reconcile(
    ring: &mut RootRing,
    watch: &mut WatchState,
    staged: StagedReconcile,
    memo_root: &Root,
) -> CommitStaged {
    let chained_tail = staged.disk_root != *memo_root && ring.chains(&staged.disk_root, memo_root);
    if watch.root.as_ref() != Some(&staged.watch_root)
        || watch.scope != staged.watch_scope
        || watch.unread != staged.watch_unread
        || watch.rescopes != staged.watch_rescopes
        || (staged.disk_root != *memo_root && !chained_tail)
        || watch.is_silent_prefix(ring, &staged.watch_root, &staged.disk_root, memo_root)
            != staged.silent
    {
        return CommitStaged::Raced(Box::new(staged));
    }
    let frame = staged.payload.map(|payload| {
        let mut frame = crate::write::assemble_delta(
            ring.allocate_seq(),
            staged.watch_root,
            staged.disk_root.clone(),
            None, // §7.1: actor ABSENT — never invented
            None, // §7.1: now ABSENT — never invented
            payload.files,
        );
        frame.rescope = payload.rescope;
        frame.overflow = payload.overflow;
        frame.effects = payload.effects;
        frame
    });
    let retired = watch.watcher.advance(staged.prepared, &staged.removed);
    let next_credit = chained_tail.then(|| (staged.disk_root.clone(), memo_root.clone()));
    watch.root = Some(staged.disk_root);
    watch.take_scope(&staged.scope);
    watch.silent_credit = next_credit;
    if let Some(frame) = &frame {
        ring.advance(frame.clone());
    }
    CommitStaged::Committed {
        frame: frame.map(Box::new),
        retired,
    }
}

/// The step [`reconcile_delta`] and [`reconcile_moved`] share once the movers
/// are known: `diff` against the baseline at `watch_root`, `leaf` the
/// observed leaf of a path now, `scope` the one the observed root folds under.
#[allow(clippy::too_many_arguments)]
fn reconcile_diff(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    watch_root: Root,
    diff: &fs::LeafDiff,
    leaf: &dyn Fn(&str) -> Option<[u8; 32]>,
    scope: &fs::domain::Scope,
    disk_root: &Root,
) -> Result<Option<DeltaFrame>, Box<ErrorBody>> {
    match reconcile_diff_inner(
        ws_root, ring, watch, watch_root, diff, leaf, scope, disk_root, None,
    )? {
        BoundedReconcile::Applied(frame) => Ok(frame.map(|f| *f)),
        BoundedReconcile::Deferred => unreachable!("unbounded reconcile never defers"),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn reconcile_diff_inner(
    ws_root: &fs::WorkspaceRoot,
    ring: &mut RootRing,
    watch: &mut WatchState,
    watch_root: Root,
    diff: &fs::LeafDiff,
    leaf: &dyn Fn(&str) -> Option<[u8; 32]>,
    scope: &fs::domain::Scope,
    disk_root: &Root,
    max_bytes: Option<usize>,
) -> Result<BoundedReconcile, Box<ErrorBody>> {
    // An already-recorded commit needs only replacement bytes. Its before
    // bodies cannot affect the silent transition and need no admission or I/O.
    let silent = watch.is_silent(ring, &watch_root, disk_root);
    let mut changes = fs::WatchChanges::default();
    let mut upserts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut bytes_read: usize = 0;
    // Pre-check byte budget against disk metadata and baseline entry lengths
    // before reading any disk file or RawStore segment under `.meridian/write.lock`.
    if let Some(cap) = max_bytes {
        let mut planned_bytes: usize = 0;
        for path in diff.added.iter().chain(diff.changed.iter()) {
            if let Ok(meta) = std::fs::metadata(ws_root.0.join(path)) {
                planned_bytes =
                    planned_bytes.saturating_add(usize::try_from(meta.len()).unwrap_or(usize::MAX));
                if planned_bytes > cap {
                    return Ok(BoundedReconcile::Deferred);
                }
            }
        }
        if !silent {
            for path in diff.changed.iter().chain(diff.removed.iter()) {
                if let Some(len) = watch.watcher.entry_len(path) {
                    planned_bytes =
                        planned_bytes.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
                    if planned_bytes > cap {
                        return Ok(BoundedReconcile::Deferred);
                    }
                }
            }
        }
    }
    for path in &diff.added {
        let Some(bytes) = read_verified(ws_root, path, leaf(path))? else {
            return Ok(BoundedReconcile::Applied(None));
        };
        bytes_read = bytes_read.saturating_add(bytes.len());
        if max_bytes.is_some_and(|cap| bytes_read > cap) {
            return Ok(BoundedReconcile::Deferred);
        }
        if !silent {
            changes.added.push((path.clone(), bytes.clone()));
        }
        upserts.push((path.clone(), bytes));
    }
    for path in &diff.changed {
        let before = if silent {
            None
        } else {
            let bytes = watch
                .watcher
                .baseline_bytes(path)
                .map_err(|error| backing_error(&error))?
                .expect("a changed path is a baseline entry")
                .bytes()
                .to_vec();
            bytes_read = bytes_read.saturating_add(bytes.len());
            if max_bytes.is_some_and(|cap| bytes_read > cap) {
                return Ok(BoundedReconcile::Deferred);
            }
            Some(bytes)
        };
        let Some(after) = read_verified(ws_root, path, leaf(path))? else {
            return Ok(BoundedReconcile::Applied(None));
        };
        bytes_read = bytes_read.saturating_add(after.len());
        if max_bytes.is_some_and(|cap| bytes_read > cap) {
            return Ok(BoundedReconcile::Deferred);
        }
        if let Some(before) = before {
            changes.modified.push((path.clone(), before, after.clone()));
        }
        upserts.push((path.clone(), after));
    }
    if !silent {
        for path in &diff.removed {
            let before = watch
                .watcher
                .baseline_bytes(path)
                .map_err(|error| backing_error(&error))?
                .expect("a removed path is a baseline entry")
                .bytes()
                .to_vec();
            bytes_read = bytes_read.saturating_add(before.len());
            if max_bytes.is_some_and(|cap| bytes_read > cap) {
                return Ok(BoundedReconcile::Deferred);
            }
            changes.removed.push((path.clone(), before));
        }
    }
    let prepared = watch
        .watcher
        .prepare_snapshot(upserts)
        .map_err(|error| backing_error(&error))?;
    // Internal commits moved the world — every step already emitted; sync
    // silent. The scope moves with the baseline.
    if silent {
        let retired = watch.watcher.advance(prepared, &diff.removed);
        watch.root = Some(disk_root.clone());
        watch.take_scope(scope);
        watch.silent_credit = None;
        drop(retired);
        return Ok(BoundedReconcile::Applied(None));
    }
    let classified = classify_to_wire(ws_root, &changes, watch, scope);
    let mut frame = crate::write::assemble_delta(
        ring.allocate_seq(),
        watch_root,
        disk_root.clone(),
        None, // §7.1: actor ABSENT — never invented
        None, // §7.1: now ABSENT — never invented
        classified.files,
    );
    frame.rescope = classified.rescope;
    frame.overflow = classified.overflow;
    frame.effects = external_effects(ws_root, &changes);
    let retired = watch.watcher.advance(prepared, &diff.removed);
    watch.root = Some(disk_root.clone());
    watch.take_scope(scope);
    watch.silent_credit = None;
    ring.advance(frame.clone());
    drop(retired);
    Ok(BoundedReconcile::Applied(Some(Box::new(frame))))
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
        let one = std::collections::BTreeMap::from([(path.to_owned(), (bytes, digest))]);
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
    watch.root = Some(seen.root.clone());
    watch.scope = Some(seen.scope.clone());
    watch.silent_credit = None;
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
    let Some(watch_root) = watch.root.as_ref() else {
        return Ok(false);
    };
    if *watch_root == seen.root {
        watch.take_scope(&seen.scope);
        watch.silent_credit = None;
        return Ok(true);
    }
    let Some(diff) = watch.watcher.diff_leaves(&seen.leaves) else {
        return Ok(false);
    };
    let mut upserts: Vec<(String, Vec<u8>)> = Vec::new();
    for path in diff.added.iter().chain(&diff.changed) {
        let Some(bytes) = read_verified(ws_root, path, seen.leaves.get(path).copied())? else {
            return Ok(false);
        };
        upserts.push((path.clone(), bytes));
    }
    let prepared = watch
        .watcher
        .prepare_snapshot(upserts)
        .map_err(|error| backing_error(&error))?;
    let retired = watch.watcher.advance(prepared, &diff.removed);
    watch.root = Some(seen.root.clone());
    watch.take_scope(&seen.scope);
    watch.silent_credit = None;
    drop(retired);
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
    let bytes = match std::fs::read(ws_root.0.join(path)) {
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
/// degradation, module header).
fn external_effects(
    ws_root: &fs::WorkspaceRoot,
    changes: &fs::WatchChanges,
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
/// `watch` is the baseline the changes are against, `scope` the one in effect
/// now: a re-scope between them, or one a door told before the files it
/// admitted were read, puts the entering paths into the count.
fn classify_to_wire(
    ws_root: &fs::WorkspaceRoot,
    changes: &fs::WatchChanges,
    watch: &WatchState,
    scope: &fs::domain::Scope,
) -> Classified {
    classify_to_wire_scopes(ws_root, changes, watch.scope.as_ref(), &watch.unread, scope)
}

fn classify_to_wire_scopes(
    ws_root: &fs::WorkspaceRoot,
    changes: &fs::WatchChanges,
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
    let (gone, still): (Rows<'_>, Rows<'_>) = changes
        .removed
        .iter()
        .partition(|(path, _)| ws_root.0.join(path).symlink_metadata().is_err());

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
    if cause.is_none() && gone.len() == 1 && added.len() == 1 && gone[0].1 == added[0].1 {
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
        files.push(match doc_of(before) {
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
                files.push(unattested_entry(path, before));
            }
        }
    }

    // Births, and under a re-scope the cause file's own row, which states a
    // disk fact and rides; the entering paths are in the count.
    for (path, after) in added {
        files.push(match doc_of(after) {
            Some(doc) => {
                let fd = model::delta::file_delta(None, Some(&doc)).expect("state changed");
                wire_map::project_file_delta(path, &fd)
            }
            None => degraded_entry(path, FileChange::Created),
        });
    }

    files.extend(modified_entries(changes));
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
/// never-duplicated posture).
fn modified_entries(changes: &fs::WatchChanges) -> Vec<DeltaFile> {
    let mut out = Vec::new();
    for (path, before, after) in &changes.modified {
        match (doc_of(before), doc_of(after)) {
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
        let mut watch = WatchState::new(root);
        watch.scope = Some(builtin.clone());
        let scope = text.map_or(builtin, fs::domain::Scope::markdown);
        classify_to_wire(root, changes, &watch, &scope)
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
