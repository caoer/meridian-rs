//! Resident-index `remove` door (`docs/wire-contract.md` § A.3,
//! `docs/node-rev-merkle-spec.md` § 6.8).
//!
//! Computes inbound referrers (body wikilinks/embeds, ambient `meridian-lock`
//! pins, and keyed frontmatter wikilinks) against the warmed resident
//! [`WorkspaceEngine`] **outside** `.meridian/write.lock`, using each residency
//! slot's inline [`model::catalog::LinkBloom`] so non-referring cold bodies
//! (including non-referring lock holders) are never hydrated.
//!
//! Before `.meridian/write.lock`, resolves the published `(ring, memo)` pair
//! (seeding a cold memo unlocked via `write_door_pair`). On an unordered feed
//! or on the final attempt, runs the full tree observation unlocked
//! (`DoorPlane::refreshed`) ahead of the lock. Inside `.meridian/write.lock`,
//! runs only a bounded vouched observation (`door_observation_vouched`, never
//! a whole-tree walk) — on non-final attempts releasing the lock to re-warm
//! outside it (`DriftRetry`) if the vouch misses on an ordered feed or a feed
//! loss lands before the lock — then verifies that `root_before` matches
//! `engine.at_fingerprint`. If a small non-domain-config drift
//! (`<= MAX_DRIFT_FILES`) landed between the unlocked scan and lock
//! acquisition and no drifted file collides with the target's basename or
//! aliases (including slash-bearing qualified aliases), incrementally checks
//! only the drifted files under the lock. Otherwise releases
//! `.meridian/write.lock`, re-warms outside the lock, and retries up to
//! [`MAX_REMOVE_ATTEMPTS`].

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wire::{ErrorBody, ErrorCode, ResponseBody, Root};
use wire_serve::write::{
    ReferrerCheck, ReferrerCounts, RemoveArgs, RemoveGuardOutcome, ResidentDoor,
    ResidentRemoveGuard, WriteCache, add_doc_referrers, into_referrers, path_confined,
};

use crate::engine::WorkspaceEngine;
use crate::registry::{COLD_BUILD_WAIT, DOOR_COOKIE_TIMEOUT, Registry};
#[cfg(test)]
use crate::server::write_door_memo;
use crate::server::{warm_err_to_wire, write_door_pair};

/// Bounded outer warm-and-verify attempts when concurrent writers continuously
/// trigger resolution-affecting, domain-config, unvouched-feed, or bulk
/// (`> MAX_DRIFT_FILES`) drift.
const MAX_REMOVE_ATTEMPTS: usize = 4;

/// Maximum leaf moves verified incrementally under `.meridian/write.lock`
/// before releasing the flock and re-warming outside the lock.
const MAX_DRIFT_FILES: usize = 64;

/// Maximum cumulative bytes read from drifted files under `.meridian/write.lock`
/// before releasing the flock and re-warming outside the lock.
const MAX_DRIFT_BYTES: usize = 4 << 20;

/// Pre-computed unlocked inbound-referrer scan for one target path against one
/// immutable [`WorkspaceEngine`] generation.
struct CheckedReferrers {
    /// Whether `target` was a member of `engine` (`engine.leaves` or
    /// `engine.unserved`).
    target_in_engine: bool,
    /// Stage-1 keys (`basename_lc(target)` and all lowercased frontmatter
    /// aliases) that can resolve to `target`, when `target` was parsed in
    /// `engine`.
    target_keys: BTreeSet<String>,
    /// Per-edge counts keyed by `(source_path, kind, frontmatter_key)`.
    counts: ReferrerCounts,
}

struct VerifyCtx<'a> {
    engine: &'a WorkspaceEngine,
    checked: &'a CheckedReferrers,
    target: &'a str,
}

/// Serve wire `Op::Remove` through the resident daemon without holding
/// `.meridian/write.lock` across a full-corpus read or parse.
#[cfg(test)]
pub(crate) fn serve(
    registry: &Registry,
    ws: &Path,
    args: &RemoveArgs,
) -> Result<ResponseBody, Box<ErrorBody>> {
    serve_until(registry, ws, args, None)
}

/// As [`serve`], bounding the entire admission (cold gate, warm, memo borrow,
/// observation, and in-hold check before unlink) to `deadline`.
pub(crate) fn serve_until(
    registry: &Registry,
    ws: &Path,
    args: &RemoveArgs,
    deadline: Option<Instant>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    serve_inner_until(registry, ws, args, deadline, |_, _| {})
}

fn remove_deadline_refusal() -> Box<ErrorBody> {
    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
    busy.message =
        Some("remove deadline elapsed before commit — nothing was removed; retry".to_owned());
    Box::new(busy)
}

#[cfg_attr(not(test), allow(dead_code))]
fn serve_inner(
    registry: &Registry,
    ws: &Path,
    args: &RemoveArgs,
    before_lock: impl FnMut(usize, &WorkspaceEngine),
) -> Result<ResponseBody, Box<ErrorBody>> {
    serve_inner_until(registry, ws, args, None, before_lock)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn serve_inner_until(
    registry: &Registry,
    ws: &Path,
    args: &RemoveArgs,
    deadline: Option<Instant>,
    mut before_lock: impl FnMut(usize, &WorkspaceEngine),
) -> Result<ResponseBody, Box<ErrorBody>> {
    let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
    path_confined(&ws_root, &args.path)?;

    let mut look_timed_out = false;
    for attempt in 0..MAX_REMOVE_ATTEMPTS {
        let remaining = || -> Result<Option<Duration>, Box<ErrorBody>> {
            let Some(end) = deadline else {
                return Ok(None);
            };
            let rem = end.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(remove_deadline_refusal());
            }
            Ok(Some(rem))
        };
        let cold_wait = remaining()?.map_or(COLD_BUILD_WAIT, |r| COLD_BUILD_WAIT.min(r));
        match registry
            .cold_gate_within(ws, cold_wait)
            .map_err(|e| warm_err_to_wire(&e))?
        {
            crate::registry::ColdGate::Serve => {}
            crate::registry::ColdGate::Warming => {
                let mut e = ErrorBody::new(ErrorCode::CorpusWarming);
                e.message = Some(
                    "the drawer is still warming: this workspace has no resident corpus engine \
                     yet (cold start), and the whole-corpus rebuild is running in the \
                     background — transient; the same request serves once the rebuild lands. \
                     `hello`/`mounts` staying green is config health, not corpus readiness."
                        .to_owned(),
                );
                return Err(Box::new(e));
            }
            crate::registry::ColdGate::Failed(cause) => {
                let mut e = ErrorBody::new(ErrorCode::IoError);
                e.cause = Some(cause);
                e.message = Some(
                    "the background drawer rebuild failed — fix the cause; the next corpus \
                     read kicks a fresh rebuild"
                        .to_owned(),
                );
                return Err(Box::new(e));
            }
        }
        let (_, engine) = registry
            .warm_generation_until(ws, deadline)
            .map_err(|e| warm_err_to_wire(&e))?;
        let checked = scan_resident_referrers(&engine, &args.path.0)?;
        let ctx = VerifyCtx {
            engine: &engine,
            checked: &checked,
            target: &args.path.0,
        };
        before_lock(attempt, &engine);

        let entry_wait = remaining()?.map_or(DOOR_COOKIE_TIMEOUT, |r| DOOR_COOKIE_TIMEOUT.min(r));
        let (ring, cache) = write_door_pair(registry, ws, entry_wait)?;
        let final_attempt = attempt + 1 == MAX_REMOVE_ATTEMPTS;
        let ordered_non_final = !final_attempt && registry.has_ordered_live_feed(ws);
        let vouching = ordered_non_final && !look_timed_out;
        let plane =
            crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache).until(deadline);
        if vouching {
            plane
                .follow_feed()
                .map_err(|e| wire_serve::write::door_memo_refusal(&e))?;
        } else {
            plane
                .refreshed()
                .map_err(|e| wire_serve::write::door_memo_refusal(&e))?;
        }
        let unvouched = Cell::new(false);
        let saw_look_timeout = Cell::new(false);
        let observe = || {
            observe_for_remove(
                registry,
                ws,
                &cache,
                &plane,
                &unvouched,
                &saw_look_timeout,
                ordered_non_final,
                vouching,
                final_attempt,
                deadline,
            )
        };
        let observed_unvouched = || unvouched.get();
        let verify = |root: &fs::WorkspaceRoot,
                      door_cache: &WriteCache,
                      root_before: &Root,
                      before_doc: &model::Document| {
            let phase = timing::op::phase("remove.verify");
            let outcome = verify_under_lock(root, door_cache, &ctx, root_before, before_doc);
            phase.stop();
            outcome
        };
        let guard = ResidentRemoveGuard {
            observed_unvouched: &observed_unvouched,
            verify: &verify,
        };
        match wire_serve::write::remove_with_guard_until(
            &ws_root,
            Some(&plane),
            args,
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: Some(&plane),
            }),
            Some(&guard),
            deadline,
        )? {
            RemoveGuardOutcome::Done(out) => {
                return Ok(wire_serve::write::remove_response(args.path.clone(), &out));
            }
            RemoveGuardOutcome::DriftRetry => {
                if saw_look_timeout.get() {
                    look_timed_out = true;
                }
            }
        }
    }

    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
    busy.message = Some(format!(
        "workspace kept moving across {MAX_REMOVE_ATTEMPTS} resident remove verification \
         attempts — transient, retry. Nothing was removed."
    ));
    Err(Box::new(busy))
}

/// Flock-held currency observation for `Op::Remove`:
/// - Always runs a bounded [`Registry::door_observation_probe`] capped at
///   [`crate::ring::DETECT_CADENCE`] (and the remaining remove `deadline`)
///   under `.meridian/write.lock` (cookie barrier + `apply_pending`, never a
///   full-corpus floor walk under the lock).
/// - When `vouching` (ordered live feed, non-final attempt, no prior
///   `LookTimedOut`): any non-`Vouched` probe (`Unproven` or `LookTimedOut`)
///   marks `unvouched = true` (and records `saw_look_timeout` on
///   `LookTimedOut`) and returns immediately WITHOUT calling
///   `plane.chain_head()` so `remove_with_guard_until` drops
///   `.meridian/write.lock` at once (`DriftRetry`) and re-warms outside it
///   (the retry after `LookTimedOut` takes the `!vouching` off-lock
///   `DoorPlane::refreshed` path instead of repeating another 250 ms vouch).
/// - When `!vouching` (unordered/failed feed, after a prior `LookTimedOut`, or
///   `final_attempt` so standing unvouchable states like `COOKIE_HOLDOFF`,
///   `Calibration::Unavailable`, or blocked `.meridian/cookies` never brick
///   `Op::Remove`): the whole tree was observed before the flock
///   ([`DoorPlane::refreshed`], which also binds `guard_feed` via
///   `follow_feed`). Under the flock, `door_observation_probe` still keeps the
///   bounded cookie barrier on a healthy ordered feed, and
///   [`DoorPlane::chain_head`] settles what the feed delivered since via
///   non-swallowed `apply_pending_if_no_losses_and_lock_memo` (never walking
///   under the lock). On non-final `!vouching` attempts (with deadline
///   remaining), a `WouldBlock` feed-loss refusal maps to `DriftRetry` rather
///   than aborting attempt 0 as `WorkspaceBusy`. Degraded window: on
///   `FeedSlot::Failed` or unordered streams where no in-flock cookie barrier
///   exists, an external link written outside the daemon between
///   `DoorPlane::refreshed` and lock acquisition is not re-walked under
///   `.meridian/write.lock`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal remove observation seam carrying lock-plane state and admission deadline"
)]
fn observe_for_remove(
    registry: &Registry,
    ws: &Path,
    cache: &std::sync::Arc<std::sync::Mutex<fs::DomainCache>>,
    plane: &crate::ring::DoorPlane<'_>,
    unvouched: &Cell<bool>,
    saw_look_timeout: &Cell<bool>,
    ordered_non_final: bool,
    vouching: bool,
    final_attempt: bool,
    deadline: Option<Instant>,
) -> std::io::Result<model::MerkleRoot> {
    plane.require_published_pair()?;
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "remove deadline elapsed before commit — nothing was removed; retry",
        ));
    }
    let budget = deadline.map_or(crate::ring::DETECT_CADENCE, |end| {
        crate::ring::DETECT_CADENCE.min(end.saturating_duration_since(Instant::now()))
    });
    match registry.door_observation_probe(ws, cache, budget) {
        crate::registry::VouchedProbe::Vouched(_) => {}
        crate::registry::VouchedProbe::LookTimedOut => {
            saw_look_timeout.set(true);
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "remove deadline elapsed before commit — nothing was removed; retry",
                ));
            }
            if vouching {
                unvouched.set(true);
                return Ok(model::MerkleRoot(String::new()));
            }
        }
        crate::registry::VouchedProbe::Unproven => {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "remove deadline elapsed before commit — nothing was removed; retry",
                ));
            }
            if ordered_non_final {
                unvouched.set(true);
                return Ok(model::MerkleRoot(String::new()));
            }
        }
    }
    match plane.chain_head() {
        Ok(head) => {
            unvouched.set(false);
            Ok(head)
        }
        Err(e)
            if !final_attempt
                && e.kind() == std::io::ErrorKind::WouldBlock
                && deadline.is_none_or(|end| Instant::now() < end) =>
        {
            unvouched.set(true);
            Ok(model::MerkleRoot(String::new()))
        }
        Err(e) => Err(e),
    }
}

fn collect_target_keys(target: &str, aliases: &[String]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    keys.insert(model::basename_lc(target));
    for alias in aliases {
        keys.insert(alias.clone());
    }
    keys
}

/// Unlocked pass over `engine`: on eager engines scan in-memory docs directly;
/// on resident engines prune candidates with each slot's inline [`LinkBloom`]
/// (covering body wikilinks/embeds, keyed frontmatter wikilinks, and ambient
/// `meridian-lock` pins) and scan-pin each matching candidate once.
fn scan_resident_referrers(
    engine: &WorkspaceEngine,
    target: &str,
) -> Result<CheckedReferrers, Box<ErrorBody>> {
    let phase = timing::op::phase("remove.referrers");
    let target_rel = PathBuf::from(target);
    let target_in_engine =
        engine.leaves.contains_key(&target_rel) || engine.unserved.contains_key(target);
    let Some(aliases) = engine.aliases_of(target) else {
        phase.stop();
        return Ok(CheckedReferrers {
            target_in_engine,
            target_keys: BTreeSet::new(),
            counts: BTreeMap::new(),
        });
    };

    let target_keys = collect_target_keys(target, &aliases);
    let mut counts = ReferrerCounts::new();

    if let Some(docs) = engine.eager_docs() {
        for (src, doc) in docs {
            add_doc_referrers(&engine.index, src, doc, target, &mut counts);
        }
    } else {
        let masks =
            model::catalog::LinkBloom::masks_for_keys(target_keys.iter().map(String::as_str));
        for src in engine.link_candidates(&masks) {
            if src == target {
                continue;
            }
            let _ = model::catalog::scan(engine, src, |doc| {
                add_doc_referrers(&engine.index, src, doc, target, &mut counts);
            })
            .map_err(wire_serve::read::member_fault)?;
        }
    }

    phase.stop();
    Ok(CheckedReferrers {
        target_in_engine,
        target_keys,
        counts,
    })
}

fn is_domain_config_rel(rel: &Path) -> bool {
    rel == Path::new(fs::domain::DOMAIN_CONFIG_PATH)
        || rel == Path::new(fs::domain::CONFIG_FILE_NAME)
}

/// Whether a drifted path `rel_str` can alter `CorpusIndex::resolve_linkpath`
/// for unchanged files targeting any key in `target_keys` — covering both
/// bare basename collisions and slash-bearing frontmatter aliases whose
/// qualified path (`area/page.md`, `sub/area/page.md`) shadows or unmasks the
/// alias.
fn path_collides_with_keys(rel_str: &str, target_keys: &BTreeSet<String>) -> bool {
    if target_keys.contains(&model::basename_lc(rel_str)) {
        return true;
    }
    target_keys
        .iter()
        .any(|k| model::catalog::path_matches_qualified_key(rel_str, k))
}

enum DriftSnapshot {
    Clean,
    Retry,
    Moves(Vec<(PathBuf, Option<[u8; 32]>)>),
}

/// Under one bounded memo hold, check live domain rules (covering both
/// `meridian/domain.md` and non-markdown `mdfs_config.yaml`) against
/// `memo.overlay_scope()` and collect `leaf_delta` when `root_before` moved
/// past `engine.at_fingerprint`.
fn snapshot_drift_under_lock(
    root: &fs::WorkspaceRoot,
    door_cache: &WriteCache,
    engine: &WorkspaceEngine,
    root_before: &Root,
) -> Result<DriftSnapshot, Box<ErrorBody>> {
    let live_scope = fs::domain::Scope::load(root).map_err(|e| warm_err_to_wire(&e))?;
    let mut memo =
        fs::lock_within(door_cache, Some(DOOR_COOKIE_TIMEOUT)).map_err(|e| warm_err_to_wire(&e))?;
    if memo
        .overlay_scope()
        .is_ok_and(|seen| seen.domain != live_scope.domain)
    {
        memo.feed_gen().note_loss("domain_config");
        return Ok(DriftSnapshot::Retry);
    }
    if root_before.0 == engine.at_fingerprint.0 {
        return Ok(DriftSnapshot::Clean);
    }
    let Ok(memo_root) = memo.overlay_root() else {
        return Ok(DriftSnapshot::Retry);
    };
    if memo_root.0 != root_before.0 {
        return Ok(DriftSnapshot::Retry);
    }
    let plan = memo.leaf_delta_plan(Some(&engine.at_fingerprint), &engine.leaves);
    drop(memo);
    Ok(DriftSnapshot::Moves(plan.into_moves(&engine.leaves)))
}

/// Flock-held verification against a vouched `root_before`.
fn verify_under_lock(
    root: &fs::WorkspaceRoot,
    door_cache: &WriteCache,
    ctx: &VerifyCtx<'_>,
    root_before: &Root,
    before_doc: &model::Document,
) -> Result<ReferrerCheck, Box<ErrorBody>> {
    let VerifyCtx {
        engine,
        checked,
        target,
    } = *ctx;

    // Authoritative `target_keys` from `before_doc` (guaranteed fresh by
    // `if_file_rev` CAS).
    let target_keys = collect_target_keys(target, &model::doc_aliases(before_doc));

    let moves = match snapshot_drift_under_lock(root, door_cache, engine, root_before)? {
        DriftSnapshot::Retry => return Ok(ReferrerCheck::DriftRetry),
        DriftSnapshot::Clean => {
            if checked.target_in_engine && target_keys != checked.target_keys {
                return Ok(ReferrerCheck::DriftRetry);
            }
            return Ok(ReferrerCheck::Ready(into_referrers(checked.counts.clone())));
        }
        DriftSnapshot::Moves(moves) => moves,
    };

    // Domain-config or scope-only drift can admit new hash-domain members
    // outside `memo.leaves` (`DomainCache::overlay_membership`), so always
    // re-warm outside `.meridian/write.lock`.
    if moves.is_empty() || moves.iter().any(|(rel, _)| is_domain_config_rel(rel)) {
        return Ok(ReferrerCheck::DriftRetry);
    }

    // Target was absent from `engine`: if it is also absent from `moves` (and
    // domain config did not change), it is an out-of-domain addressable file
    // that cannot be indexed in `CorpusIndex` and has no hash-domain referrers.
    // Otherwise it entered the domain after `engine` warmed -> re-warm.
    if !checked.target_in_engine {
        let entered_domain = moves
            .iter()
            .any(|(rel, digest)| rel == Path::new(target) && digest.is_some());
        return Ok(if entered_domain {
            ReferrerCheck::DriftRetry
        } else {
            ReferrerCheck::Ready(Vec::new())
        });
    }

    if moves.len() > MAX_DRIFT_FILES || target_keys != checked.target_keys {
        return Ok(ReferrerCheck::DriftRetry);
    }

    // Pass 1: metadata-only disqualifiers over all movers before any disk I/O
    // under `.meridian/write.lock`.
    for (rel, _) in &moves {
        let Some(rel_str) = rel.to_str() else {
            continue;
        };
        if rel_str == target || path_collides_with_keys(rel_str, &target_keys) {
            return Ok(ReferrerCheck::DriftRetry);
        }
        if engine
            .aliases_of(rel_str)
            .is_some_and(|old| old.iter().any(|a| target_keys.contains(a)))
        {
            return Ok(ReferrerCheck::DriftRetry);
        }
    }

    // Pass 2: bounded `O_NOFOLLOW` read + parse of surviving moved files.
    apply_drifted_moves(root, engine, checked, target, &target_keys, moves)
}

fn apply_drifted_moves(
    root: &fs::WorkspaceRoot,
    engine: &WorkspaceEngine,
    checked: &CheckedReferrers,
    target: &str,
    target_keys: &BTreeSet<String>,
    moves: Vec<(PathBuf, Option<[u8; 32]>)>,
) -> Result<ReferrerCheck, Box<ErrorBody>> {
    let mut moved_paths: BTreeSet<String> = BTreeSet::new();
    let mut new_counts: ReferrerCounts = ReferrerCounts::new();
    let mut total_bytes: usize = 0;
    for (rel, digest_opt) in moves {
        let Some(rel_str) = rel.to_str() else {
            continue;
        };
        moved_paths.insert(rel_str.to_owned());

        let Some(expected_digest) = digest_opt else {
            continue;
        };
        let bytes = match fs::read_member_nofollow(&root.0, &rel) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(ReferrerCheck::DriftRetry),
            Err(err) if err.kind() == std::io::ErrorKind::IsADirectory => {
                return Ok(ReferrerCheck::DriftRetry);
            }
            Err(err) => {
                let mut body = ErrorBody::new(ErrorCode::IoError);
                body.path = Some(wire::Path(rel_str.to_owned()));
                body.cause = Some(err.to_string());
                return Err(Box::new(body));
            }
        };
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_DRIFT_BYTES {
            return Ok(ReferrerCheck::DriftRetry);
        }
        if model::leaf_digest(&bytes) != expected_digest {
            return Ok(ReferrerCheck::DriftRetry);
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            // Unserved invalid UTF-8 member emits no links or aliases.
            continue;
        };
        let doc = model::build(text.to_owned(), syntax::parse(text));
        if model::doc_aliases(&doc)
            .iter()
            .any(|a| target_keys.contains(a))
        {
            return Ok(ReferrerCheck::DriftRetry);
        }
        add_doc_referrers(&engine.index, rel_str, &doc, target, &mut new_counts);
    }

    let mut merged: ReferrerCounts = checked
        .counts
        .iter()
        .filter(|((src, _, _), _)| !moved_paths.contains(src))
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    for (k, v) in new_counts {
        *merged.entry(k).or_insert(0) += v;
    }
    Ok(ReferrerCheck::Ready(into_referrers(merged)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::state::StateStore;
    use wire::{NodeRev, Path as WirePath, ReferrerKind};

    fn write_file(root: &Path, rel: &str, body: &str) {
        let abs = root.join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(abs, body).unwrap();
    }

    fn rev_of(root: &Path, rel: &str) -> NodeRev {
        let raw = std::fs::read_to_string(root.join(rel)).unwrap();
        NodeRev(
            model::build(raw.clone(), syntax::parse(&raw))
                .root
                .node_rev
                .0,
        )
    }

    fn resident_registry_with_cap(
        home: &Path,
        body_cap: usize,
    ) -> (Registry, Arc<crate::residency::Host>) {
        let cache_root = home.join("cache");
        std::fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(body_cap),
            crate::raw_store::RawStore::new(&home.join("backing")).unwrap(),
        ));
        let registry = Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(Arc::clone(&host)));
        (registry, host)
    }

    fn resident_registry(home: &Path) -> Registry {
        resident_registry_with_cap(home, 64 << 20).0
    }

    fn remove_args(path: &str, rev: NodeRev) -> RemoveArgs {
        RemoveArgs {
            id: None,
            path: WirePath(path.to_owned()),
            if_file_rev: Some(rev),
            actor: None,
            now: None,
            if_root: None,
            dry: false,
        }
    }

    #[test]
    fn resident_remove_parity_across_all_referrer_kinds_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let target_raw =
            "---\naliases: [special-alias]\n---\n# Target\n\nSelf link [[target]] ignored.\n";
        write_file(&ws, "target.md", target_raw);
        let target_doc = model::build(target_raw.to_owned(), syntax::parse(target_raw));
        let token = model::fingerprint::fingerprint(&target_doc, &target_doc.root)
            .expect("target fingerprint")
            .into_string();
        let mut l = lock::Lock::new();
        l.upsert_pin(lock::PinEntry::new(
            "target",
            &target_doc.root.node_rev.0,
            lock::Selector::Path(Vec::new()),
            &token,
        ));

        write_file(
            &ws,
            "wiki.md",
            "# W\nSee [[target]] and ![[special-alias]].\n",
        );
        write_file(
            &ws,
            "fm.md",
            "---\nowner: \"[[special-alias]]\"\n---\n# FM\n",
        );
        write_file(
            &ws,
            "pinned.md",
            &format!("# Pinned\n\n{}\n", lock::render(&l)),
        );
        write_file(&ws, "unrelated.md", "# Unrelated\nLinks to [[other]].\n");

        let registry = resident_registry(dir.path());
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let err = serve(&registry, &ws, &args).expect_err("referenced target must refuse");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        let referrers = err.referrers.expect("referrers list");
        let got: Vec<_> = referrers
            .iter()
            .map(|r| (r.path.as_str(), r.kind, r.key.as_deref(), r.count))
            .collect();
        assert_eq!(
            got,
            vec![
                ("fm.md", ReferrerKind::Frontmatter, Some("owner"), 1),
                ("pinned.md", ReferrerKind::Pin, None, 1),
                ("wiki.md", ReferrerKind::Wikilink, None, 1),
                ("wiki.md", ReferrerKind::Embed, None, 1),
            ]
        );

        // Unlink all referrers, then remove succeeds cleanly.
        write_file(&ws, "wiki.md", "# W\nCleared.\n");
        write_file(&ws, "fm.md", "# FM\nCleared.\n");
        write_file(&ws, "pinned.md", "# Pinned\nCleared.\n");
        let ok = serve(&registry, &ws, &args).expect("unreferenced remove succeeds");
        assert!(matches!(ok, ResponseBody::Remove { .. }));
        assert!(!ws.join("target.md").exists());
    }

    #[test]
    fn resident_remove_does_not_hydrate_unrelated_cold_slots_or_lock_holders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");
        let other_raw = "# Other\n";
        let other_doc = model::build(other_raw.to_owned(), syntax::parse(other_raw));
        let token = model::fingerprint::fingerprint(&other_doc, &other_doc.root)
            .expect("other fingerprint")
            .into_string();
        let mut l = lock::Lock::new();
        l.upsert_pin(lock::PinEntry::new(
            "other",
            &other_doc.root.node_rev.0,
            lock::Selector::Path(Vec::new()),
            &token,
        ));
        write_file(
            &ws,
            "unrelated_locker.md",
            &format!("# Locker\n\n{}\n", lock::render(&l)),
        );
        for i in 0..8 {
            write_file(
                &ws,
                &format!("cold_{i}.md"),
                &format!("# Cold {i}\nRefers to [[other]].\n"),
            );
        }

        // With a generous body cap, any hydrated body stays counted in
        // `report.bodies`; zero matching candidates means zero cold bodies
        // (and zero unrelated lock holders) were hydrated.
        let (registry, host) = resident_registry_with_cap(dir.path(), 64 << 20);
        let (_, engine) = registry.warm_generation(&ws).unwrap();
        let masks = model::catalog::LinkBloom::masks_for_keys(["target"]);
        assert!(
            engine.link_candidates(&masks).is_empty(),
            "unrelated cold slots and lock holders must be pruned by LinkBloom"
        );
        let checked = scan_resident_referrers(&engine, "target.md").unwrap();
        assert!(checked.counts.is_empty());
        let after = host.controller.report();
        assert_eq!(
            after.bodies, 0,
            "non-referring cold slots and unrelated lock holders must not be hydrated"
        );
        assert_eq!(after.pinned, 0, "no cold body should remain pinned");
    }

    #[test]
    fn serve_catches_external_disk_write_between_warm_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");

        let registry = resident_registry(dir.path());
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let injected = Cell::new(false);
        let err = serve_inner(&registry, &ws, &args, |_, _| {
            if !injected.replace(true) {
                // External disk write outside the daemon's write door landing
                // right after `scan_resident_referrers` and before the flock.
                write_file(&ws, "other.md", "# Other\nExternal [[target]].\n");
            }
        })
        .expect_err("external disk write adding [[target]] must be caught under flock");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        assert!(ws.join("target.md").exists(), "target must stay on disk");
    }

    #[test]
    fn serve_catches_slash_bearing_alias_unmasking_and_masking_during_drift() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        // Case 1: `area/page.md` initially shadows `target.md`'s alias `area/page`.
        // Deleting `area/page.md` between warm and lock unmasks `[[area/page]]`
        // in unchanged `src.md`, so `target.md` must NOT be deleted.
        write_file(
            &ws,
            "target.md",
            "---\naliases: [area/page]\n---\n# Target\n",
        );
        write_file(&ws, "area/page.md", "# Shadowing page\n");
        write_file(&ws, "src.md", "# Src\nLinks [[area/page]].\n");

        let registry = resident_registry(dir.path());
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let injected = Cell::new(false);
        let err = serve_inner(&registry, &ws, &args, |_, _| {
            if !injected.replace(true) {
                std::fs::remove_file(ws.join("area/page.md")).unwrap();
            }
        })
        .expect_err("deleting area/page.md unmasks alias area/page -> must refuse");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        assert!(ws.join("target.md").exists());

        // Case 2 (inverse): `area/page.md` is absent at warm time (so `src.md`
        // links `target.md`), then `area/page.md` is created before the lock
        // (masking the alias) -> DriftRetry re-warms and remove succeeds.
        let created = Cell::new(false);
        let ok = serve_inner(&registry, &ws, &args, |_, _| {
            if !created.replace(true) {
                write_file(&ws, "area/page.md", "# Restored shadow\n");
            }
        })
        .expect("creating area/page.md masks alias -> DriftRetry must allow remove");
        assert!(matches!(ok, ResponseBody::Remove { .. }));
        assert!(!ws.join("target.md").exists());
    }

    #[test]
    fn serve_catches_domain_config_widening_during_drift() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(
            &ws,
            fs::domain::DOMAIN_CONFIG_PATH,
            "---\nignore:\n  - drafts/**\n---\n# Domain\n",
        );
        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "drafts/ref.md", "# Draft\nLinks [[target]].\n");

        let registry = resident_registry(dir.path());
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let widened = Cell::new(false);
        let err = serve_inner(&registry, &ws, &args, |_, _| {
            if !widened.replace(true) {
                // Widen the domain to admit `drafts/ref.md`.
                write_file(&ws, fs::domain::DOMAIN_CONFIG_PATH, "# Domain\n");
            }
        })
        .expect_err("widening domain config admits drafts/ref.md -> must refuse");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        assert!(ws.join("target.md").exists());
    }

    /// Merkle-spec §6.8: without a vouch the tree is walked before the flock,
    /// and the step under it only settles what the feed delivered since. A
    /// link that lands in between is still in the head it answers.
    #[test]
    fn an_unvouched_remove_walks_the_tree_before_the_flock_alone() {
        let dir = tempfile::tempdir().unwrap();
        let ws_raw = dir.path().join("ws");
        std::fs::create_dir_all(&ws_raw).unwrap();
        let ws = workspace::canonicalize(&ws_raw).unwrap();
        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");
        let registry = resident_registry(&dir.path().join("home"));
        registry.warm_generation(&ws).unwrap();
        // No barrier can vouch: the sentinels' directory is a file.
        let _ = std::fs::remove_dir_all(ws.join(crate::feed::COOKIE_DIR));
        write_file(&ws, crate::feed::COOKIE_DIR, "");

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let ring = registry.ring(&ws);
        let cache = write_door_memo(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let sweeps = || cache.lock().unwrap().sweeps();
        let before = sweeps();
        let plane = crate::ring::DoorPlane::new(&registry, &ws_root, &ring, &cache);
        plane.refreshed().unwrap();
        let walked = sweeps();
        assert_eq!(walked, before + 1);

        write_file(&ws, "other.md", "# Other\nNow cites [[target]].\n");
        registry.note_dirty(&ws, &[PathBuf::from("other.md")]);
        let head = observe_for_remove(
            &registry,
            &ws,
            &cache,
            &plane,
            &Cell::new(false),
            &Cell::new(false),
            false,
            false,
            true,
            None,
        )
        .unwrap();
        assert_eq!(sweeps(), walked, "no walk under the flock");
        assert_eq!(head.0, fs::domain_snapshot(&ws_root).unwrap().1.0);

        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let err = serve(&registry, &ws, &args).expect_err("the new link holds the target");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
    }

    /// On `final_attempt` (`vouching = false`) of a healthy ordered feed,
    /// `observe_for_remove` still runs the bounded in-flock cookie barrier
    /// (`door_observation_vouched`) without walking the tree, catching an
    /// external link added after `plane.refreshed()` without manual `note_dirty`.
    #[test]
    fn final_attempt_on_ordered_feed_still_runs_vouched_barrier_under_flock() {
        let dir = tempfile::tempdir().unwrap();
        let ws_raw = dir.path().join("ws");
        std::fs::create_dir_all(&ws_raw).unwrap();
        let ws = workspace::canonicalize(&ws_raw).unwrap();
        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");
        let registry = resident_registry(&dir.path().join("home"));
        registry.warm_generation(&ws).unwrap();
        assert!(registry.has_ordered_live_feed(&ws));

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let (ring, cache) = write_door_pair(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let plane = crate::ring::DoorPlane::published(&registry, &ws_root, &ring, &cache);
        plane.refreshed().unwrap();
        let feed = registry.live_feed(&ws).unwrap();
        let cookies_before = feed.cookie_written();
        let sweeps_before = cache.lock().unwrap().sweeps();

        write_file(&ws, "other.md", "# Other\nNow cites [[target]].\n");
        let unvouched = Cell::new(false);
        let head = observe_for_remove(
            &registry,
            &ws,
            &cache,
            &plane,
            &unvouched,
            &Cell::new(false),
            false,
            false,
            true,
            None,
        )
        .unwrap();
        assert!(!unvouched.get());
        assert!(
            feed.cookie_written() > cookies_before,
            "final_attempt on an ordered feed must still run a bounded cookie barrier under the flock"
        );
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before,
            "no full-tree walk under the flock"
        );
        assert_eq!(head.0, fs::domain_snapshot(&ws_root).unwrap().1.0);
    }

    /// PR #576 R5 P1 (`remove_op.rs:180,:323`): on a non-final attempt of an
    /// ordered live feed after a prior `LookTimedOut` (`vouching = false`,
    /// `final_attempt = false`), `VouchedProbe::Unproven` must still signal
    /// `DriftRetry` (`unvouched = true`, empty head) rather than falling
    /// through to `plane.chain_head()`.
    #[test]
    fn non_final_post_look_timeout_unproven_returns_drift_retry() {
        let dir = tempfile::tempdir().unwrap();
        let ws_raw = dir.path().join("ws");
        std::fs::create_dir_all(&ws_raw).unwrap();
        let ws = workspace::canonicalize(&ws_raw).unwrap();
        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");
        let registry = resident_registry(&dir.path().join("home"));
        registry.warm_generation(&ws).unwrap();
        assert!(registry.has_ordered_live_feed(&ws));

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let (ring, cache) = write_door_pair(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let plane = crate::ring::DoorPlane::published(&registry, &ws_root, &ring, &cache);
        plane.refreshed().unwrap();

        // Force `door_observation_probe` to return `VouchedProbe::Unproven`
        // with zero pending feed losses (blocking the sentinel directory).
        let _ = std::fs::remove_dir_all(ws.join(crate::feed::COOKIE_DIR));
        write_file(&ws, crate::feed::COOKIE_DIR, "");

        let unvouched = Cell::new(false);
        let head = observe_for_remove(
            &registry,
            &ws,
            &cache,
            &plane,
            &unvouched,
            &Cell::new(false),
            true,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(
            unvouched.get() && head.0.is_empty(),
            "non-final ordered-feed Unproven after LookTimedOut must DriftRetry, got head={head:?}"
        );
    }

    #[test]
    fn serve_retries_and_returns_workspace_busy_when_drift_never_settles() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(&ws, "target.md", "# Target\n");
        let registry = resident_registry(dir.path());
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let err = serve_inner(&registry, &ws, &args, |attempt, _| {
            // Every attempt sees a resolution-affecting basename collision so
            // all MAX_REMOVE_ATTEMPTS hit DriftRetry.
            write_file(
                &ws,
                &format!("sub_{attempt}/target.md"),
                "# Colliding basename\n",
            );
        })
        .expect_err("continuous colliding drift must exhaust retries");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy);
        assert!(
            err.message
                .as_deref()
                .is_some_and(|m| m.contains("Nothing was removed.")),
            "workspace_busy must state non-mutation: {err:?}"
        );
        assert!(ws.join("target.md").exists());
    }

    #[test]
    fn serve_rejects_bad_path_before_warming_and_handles_out_of_domain_drift() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_file(&ws, "other.md", "# Other\n");
        write_file(&ws, ".hidden/note.md", "# Hidden\n");

        let registry = resident_registry(dir.path());
        let bad = remove_args("../escape.md", NodeRev("deadbeef".to_owned()));
        let err = serve(&registry, &ws, &bad).expect_err("escaping path must refuse");
        assert_eq!(err.code, ErrorCode::BadPath);

        // Out-of-domain `.hidden/note.md` with unrelated in-domain drift must
        // commit without spinning DriftRetry.
        let hidden_args = remove_args(".hidden/note.md", rev_of(&ws, ".hidden/note.md"));
        let bumped = Cell::new(false);
        let ok = serve_inner(&registry, &ws, &hidden_args, |_, _| {
            if !bumped.replace(true) {
                write_file(&ws, "other.md", "# Other updated\n");
            }
        })
        .expect("out-of-domain target under unrelated drift must succeed");
        assert!(matches!(ok, ResponseBody::Remove { .. }));
        assert!(!ws.join(".hidden/note.md").exists());
    }

    #[test]
    fn incremental_drift_verification_allows_unrelated_edits_and_catches_new_links() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "other.md", "# Other\n");

        let registry = resident_registry(dir.path());
        let (_, engine) = registry.warm_generation(&ws).unwrap();
        let checked = scan_resident_referrers(&engine, "target.md").unwrap();
        assert!(checked.counts.is_empty());
        let ctx = VerifyCtx {
            engine: &engine,
            checked: &checked,
            target: "target.md",
        };

        // 1. Unrelated concurrent edit moves root_before past engine.at_fingerprint:
        //    verify_under_lock handles it incrementally without DriftRetry.
        write_file(&ws, "unrelated_new.md", "# New unrelated\nNo link.\n");
        let ws_root = fs::WorkspaceRoot(ws.clone());
        let cache = write_door_memo(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let root_before = Root(
            registry
                .door_observation(&ws, &cache, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
        );
        assert_ne!(root_before.0, engine.at_fingerprint.0);
        let target_raw = std::fs::read_to_string(ws.join("target.md")).unwrap();
        let before_doc = model::build(target_raw.clone(), syntax::parse(&target_raw));
        let check = verify_under_lock(&ws_root, &cache, &ctx, &root_before, &before_doc).unwrap();
        match check {
            ReferrerCheck::Ready(refs) => assert_eq!(refs, [] as [wire::Referrer; 0]),
            ReferrerCheck::DriftRetry => panic!("unrelated 1-file drift must verify incrementally"),
        }

        // 2. Concurrent edit adding a link to `target` MUST be caught (no TOCTOU).
        write_file(&ws, "other.md", "# Other\nNow cites [[target]].\n");
        let root_with_link = Root(
            registry
                .door_observation(&ws, &cache, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
        );
        let check =
            verify_under_lock(&ws_root, &cache, &ctx, &root_with_link, &before_doc).unwrap();
        match check {
            ReferrerCheck::Ready(refs) => {
                assert_eq!(refs.len(), 1);
                assert_eq!(refs[0].path, "other.md");
                assert_eq!(refs[0].kind, ReferrerKind::Wikilink);
            }
            ReferrerCheck::DriftRetry => panic!("new link in drifted file must be caught directly"),
        }

        // 3. Resolution-affecting concurrent edit (new file sharing target's basename)
        //    forces DriftRetry so full index tie-breaks re-warm cleanly.
        write_file(&ws, "sub/target.md", "# Same basename\n");
        let root_collide = Root(
            registry
                .door_observation(&ws, &cache, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
        );
        let check = verify_under_lock(&ws_root, &cache, &ctx, &root_collide, &before_doc).unwrap();
        assert!(
            matches!(check, ReferrerCheck::DriftRetry),
            "basename-colliding drift must trigger DriftRetry"
        );
    }

    #[test]
    fn snapshot_drift_under_lock_matches_full_leaf_delta() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        write_file(&ws, "keep.md", "# Keep\n");
        write_file(&ws, "edit.md", "# Edit v1\n");
        write_file(&ws, "drop.md", "# Drop\n");
        write_file(&ws, "echo.md", "# Echo\n");

        let registry = resident_registry(dir.path());
        let (_, engine) = registry.warm_generation(&ws).unwrap();
        let ws_root = fs::WorkspaceRoot(ws.clone());
        let cache = write_door_memo(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();

        // 1. Ready journal path: add, edit, remove, and an echo-back revert.
        write_file(&ws, "added.md", "# Added\n");
        write_file(&ws, "edit.md", "# Edit v2\n");
        std::fs::remove_file(ws.join("drop.md")).unwrap();
        write_file(&ws, "echo.md", "# Echo temp\n");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(Path::new("echo.md"), model::leaf_digest(b"# Echo temp\n"))
                .unwrap();
            memo.overlay_leaf(Path::new("echo.md"), model::leaf_digest(b"# Echo\n"))
                .unwrap();
        }
        write_file(&ws, "echo.md", "# Echo\n");

        let root_ready = Root(
            registry
                .door_observation(&ws, &cache, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
        );
        let expected_ready = cache.lock().unwrap().leaf_delta(&engine.leaves);
        match snapshot_drift_under_lock(&ws_root, &cache, &engine, &root_ready).unwrap() {
            DriftSnapshot::Moves(got) => assert_eq!(
                got, expected_ready,
                "journal-backed leaf_delta_plan must equal full leaf_delta"
            ),
            DriftSnapshot::Clean => panic!("expected Moves on journal hit, got Clean"),
            DriftSnapshot::Retry => panic!("expected Moves on journal hit, got Retry"),
        }

        // 2. Fallback path: fresh memo without engine.at_fingerprint in root_to_leaf_seq.
        let mut fresh = fs::DomainCache::new();
        let root_fallback = Root(fresh.root(&ws_root).unwrap().0);
        let expected_fallback = fresh.leaf_delta(&engine.leaves);
        let fallback_cache = Arc::new(std::sync::Mutex::new(fresh));
        match snapshot_drift_under_lock(&ws_root, &fallback_cache, &engine, &root_fallback).unwrap()
        {
            DriftSnapshot::Moves(got) => assert_eq!(
                got, expected_fallback,
                "fallback leaf_delta_plan must equal full leaf_delta"
            ),
            DriftSnapshot::Clean => panic!("expected Moves on fallback, got Clean"),
            DriftSnapshot::Retry => panic!("expected Moves on fallback, got Retry"),
        }
    }

    #[test]
    fn serve_catches_governed_domain_widening_and_legacy_mdfs_config_widening() {
        // Path A: governed write-door edit (`overlay_leaf` + `overlay_membership`)
        // widening `meridian/domain.md` must invalidate `guard_currency()` so
        // `Op::Remove` floors, discovers `drafts/ref.md`, and refuses.
        let dir = tempfile::tempdir().unwrap();
        let ws_raw = dir.path().join("ws");
        std::fs::create_dir_all(&ws_raw).unwrap();
        let ws = workspace::canonicalize(&ws_raw).unwrap();

        write_file(
            &ws,
            fs::domain::DOMAIN_CONFIG_PATH,
            "---\nignore:\n  - drafts/**\n---\n# Domain\n",
        );
        write_file(&ws, "target.md", "# Target\n");
        write_file(&ws, "drafts/ref.md", "# Draft\nLinks [[target]].\n");

        let registry = resident_registry(&dir.path().join("home_a"));
        registry.warm_generation(&ws).unwrap();
        let cache = write_door_memo(&registry, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let widened_cfg = "# Domain\n";
        write_file(&ws, fs::domain::DOMAIN_CONFIG_PATH, widened_cfg);
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new(fs::domain::DOMAIN_CONFIG_PATH),
                model::leaf_digest(widened_cfg.as_bytes()),
            )
            .unwrap();
            memo.overlay_membership(fs::domain::Scope::markdown(widened_cfg))
                .unwrap();
        }
        let args = remove_args("target.md", rev_of(&ws, "target.md"));
        let err = serve(&registry, &ws, &args)
            .expect_err("governed meridian/domain.md widening must not unlink referenced target");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        assert!(ws.join("target.md").exists());

        // Path B: legacy `mdfs_config.yaml` widening (no version bump, non-md).
        let dir_b = tempfile::tempdir().unwrap();
        let ws_b_raw = dir_b.path().join("ws");
        std::fs::create_dir_all(&ws_b_raw).unwrap();
        let ws_b = workspace::canonicalize(&ws_b_raw).unwrap();

        write_file(
            &ws_b,
            fs::domain::CONFIG_FILE_NAME,
            "ignore:\n  - \"drafts/**\"\n",
        );
        write_file(&ws_b, "target.md", "# Target\n");
        write_file(&ws_b, "drafts/ref.md", "# Draft\nLinks [[target]].\n");

        let registry_b = resident_registry(&dir_b.path().join("home_b"));
        let args_b = remove_args("target.md", rev_of(&ws_b, "target.md"));
        let widened_b = Cell::new(false);
        let err_b = serve_inner(&registry_b, &ws_b, &args_b, |_, _| {
            if !widened_b.replace(true) {
                write_file(&ws_b, fs::domain::CONFIG_FILE_NAME, "ignore: []\n");
            }
        })
        .expect_err("legacy mdfs_config.yaml widening must be caught and refuse removal");
        assert_eq!(err_b.code, ErrorCode::RemoveRefused);
        assert!(ws_b.join("target.md").exists());
    }

    #[test]
    fn serve_handles_unvouched_ordered_feed_and_both_feed_modes_and_eager_engine() {
        // 1. Eager engine (residency: None) parity.
        let dir_e = tempfile::tempdir().unwrap();
        let ws_e_raw = dir_e.path().join("ws");
        std::fs::create_dir_all(&ws_e_raw).unwrap();
        let ws_e = workspace::canonicalize(&ws_e_raw).unwrap();
        write_file(&ws_e, "target.md", "# Target\n");
        write_file(&ws_e, "ref.md", "# Ref\n[[target]]\n");
        let cache_root_e = dir_e.path().join("cache");
        std::fs::create_dir_all(&cache_root_e).unwrap();
        let eager_reg = Registry::new(
            StateStore::new(dir_e.path().join("state.json")),
            cache_root_e,
            Vec::new(),
        );
        let err = serve(
            &eager_reg,
            &ws_e,
            &remove_args("target.md", rev_of(&ws_e, "target.md")),
        )
        .expect_err("eager engine must refuse referenced target");
        assert_eq!(err.code, ErrorCode::RemoveRefused);
        write_file(&ws_e, "ref.md", "# Ref\ncleared\n");
        let ok = serve(
            &eager_reg,
            &ws_e,
            &remove_args("target.md", rev_of(&ws_e, "target.md")),
        )
        .expect("eager engine unreferenced remove succeeds");
        assert!(matches!(ok, ResponseBody::Remove { .. }));

        // 2. Unordered fallback (`stream_ordered = false`) catches external write.
        let unordered_dir = tempfile::tempdir().unwrap();
        let unordered_ws_raw = unordered_dir.path().join("ws");
        std::fs::create_dir_all(&unordered_ws_raw).unwrap();
        let unordered_ws = workspace::canonicalize(&unordered_ws_raw).unwrap();
        write_file(&unordered_ws, "target.md", "# Target\n");
        write_file(&unordered_ws, "other.md", "# Other\n");
        let unordered_reg = resident_registry(&unordered_dir.path().join("home"));
        unordered_reg
            .stream_ordered
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(!unordered_reg.has_ordered_live_feed(&unordered_ws));
        let injected = Cell::new(false);
        let unordered_err = serve_inner(
            &unordered_reg,
            &unordered_ws,
            &remove_args("target.md", rev_of(&unordered_ws, "target.md")),
            |_, _| {
                if !injected.replace(true) {
                    write_file(&unordered_ws, "other.md", "# Other\n[[target]]\n");
                }
            },
        )
        .expect_err("unordered fallback must catch external write");
        assert_eq!(unordered_err.code, ErrorCode::RemoveRefused);

        // 3. Ordered live feed whose cookie/vouch keeps collapsing falls back
        //    to `plane.observe()` on the final attempt instead of returning
        //    permanent `WorkspaceBusy` on an idle workspace.
        let ordered_dir = tempfile::tempdir().unwrap();
        let ordered_ws_raw = ordered_dir.path().join("ws");
        std::fs::create_dir_all(&ordered_ws_raw).unwrap();
        let ordered_ws = workspace::canonicalize(&ordered_ws_raw).unwrap();
        write_file(&ordered_ws, "target.md", "# Target\n");
        let ordered_reg = resident_registry(&ordered_dir.path().join("home"));
        ordered_reg
            .stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        ordered_reg.warm_generation(&ordered_ws).unwrap();
        let attempts_seen = Cell::new(0usize);
        let ordered_ok = serve_inner(
            &ordered_reg,
            &ordered_ws,
            &remove_args("target.md", rev_of(&ordered_ws, "target.md")),
            |attempt, _| {
                attempts_seen.set(attempt + 1);
                if let Some(feed) = ordered_reg.live_feed(&ordered_ws) {
                    feed.rescan(crate::feed::RescanCause::Overflow);
                }
            },
        )
        .expect("final-attempt fallback must succeed when feed stays unvouched");
        assert!(matches!(ordered_ok, ResponseBody::Remove { .. }));
        assert!(!ordered_ws.join("target.md").exists());
        if ordered_reg.has_ordered_live_feed(&ordered_ws) {
            assert_eq!(
                attempts_seen.get(),
                MAX_REMOVE_ATTEMPTS,
                "non-final unvouched attempts retry before final-attempt fallback"
            );
        }
    }
}
