//! Resident-index `remove` door (`docs/wire-contract.md` § A.3,
//! `docs/node-rev-merkle-spec.md` § 6.8).
//!
//! Computes inbound referrers (body wikilinks/embeds, `meridian-lock` pins,
//! and keyed frontmatter wikilinks) against the warmed resident
//! [`WorkspaceEngine`] **outside** `.meridian/write.lock`, using each residency
//! slot's inline [`model::catalog::LinkBloom`] plus [`LockFacts::lock_holders`]
//! so non-referring cold bodies are never hydrated.
//!
//! Inside `.meridian/write.lock`, verifies that `root_before` matches
//! `engine.at_fingerprint`. If a small concurrent drift (`<= MAX_DRIFT_FILES`)
//! landed between the unlocked scan and lock acquisition and no drifted file
//! collides with the target's basename or aliases (so resolution of every
//! unchanged file is mathematically identical), incrementally checks only the
//! drifted files under the lock. Otherwise releases `.meridian/write.lock`,
//! re-warms outside the lock, and retries up to [`MAX_REMOVE_ATTEMPTS`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use view::walk::LockFacts as _;
use wire::{ErrorBody, ErrorCode, Referrer, ReferrerKind, ResponseBody, Root};
use wire_serve::write::{ReferrerCheck, RemoveArgs, RemoveGuardOutcome, ResidentDoor, WriteCache};

use crate::engine::WorkspaceEngine;
use crate::registry::{DOOR_COOKIE_TIMEOUT, Registry};
use crate::server::{warm_err_to_wire, write_door_memo};

/// Bounded outer warm-and-verify attempts when concurrent writers continuously
/// trigger resolution-affecting or bulk (> [`MAX_DRIFT_FILES`]) drift.
const MAX_REMOVE_ATTEMPTS: usize = 4;

/// Maximum leaf moves verified incrementally under `.meridian/write.lock`
/// before releasing the flock and re-warming outside the lock.
const MAX_DRIFT_FILES: usize = 64;

type ReferrerKey = (String, ReferrerKind, Option<String>);
type ReferrerCounts = BTreeMap<ReferrerKey, u64>;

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
pub(crate) fn serve(
    registry: &Registry,
    ws: &Path,
    args: &RemoveArgs,
) -> Result<ResponseBody, Box<ErrorBody>> {
    let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
    for _ in 0..MAX_REMOVE_ATTEMPTS {
        let (_, engine) = registry
            .warm_generation(ws)
            .map_err(|e| warm_err_to_wire(&e))?;
        let checked = scan_resident_referrers(&engine, &args.path.0)?;
        let ctx = VerifyCtx {
            engine: &engine,
            checked: &checked,
            target: &args.path.0,
        };

        let ring = registry.ring(ws);
        let cache = write_door_memo(registry, ws)?;
        let plane = crate::ring::DoorPlane::new(registry, &ws_root, &ring, &cache);
        let observe = || plane.chain_head();
        let verify = |root: &fs::WorkspaceRoot,
                      door_cache: &WriteCache,
                      root_before: &Root,
                      before_doc: &model::Document| {
            let phase = timing::op::phase("remove.verify");
            let outcome = verify_under_lock(root, door_cache, &ctx, root_before, before_doc);
            phase.stop();
            outcome
        };
        match wire_serve::write::remove_with_guard(
            &ws_root,
            Some(&plane),
            args,
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
            }),
            Some(&verify),
        )? {
            RemoveGuardOutcome::Done(out) => {
                return Ok(wire_serve::write::remove_response(args.path.clone(), &out));
            }
            RemoveGuardOutcome::DriftRetry => {}
        }
    }

    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
    busy.message = Some(format!(
        "workspace kept moving across {MAX_REMOVE_ATTEMPTS} resident remove verification \
         attempts — transient, retry"
    ));
    Err(Box::new(busy))
}

/// Unlocked pass over `engine`: prune candidates with [`LinkBloom`] and
/// [`LockFacts::lock_holders`], scan-pin each candidate once, and collect exact
/// inbound referrers.
fn scan_resident_referrers(
    engine: &WorkspaceEngine,
    target: &str,
) -> Result<CheckedReferrers, Box<ErrorBody>> {
    let phase = timing::op::phase("remove.referrers");
    let target_rel = PathBuf::from(target);
    let target_in_engine =
        engine.leaves.contains_key(&target_rel) || engine.unserved.contains_key(target);
    let Some((target_keys, masks)) = model::catalog::scan(engine, target, |doc| {
        let mut keys = BTreeSet::new();
        keys.insert(model::basename_lc(target));
        for alias in model::doc_aliases(doc) {
            keys.insert(alias);
        }
        let masks = model::catalog::target_bloom_masks(target, doc);
        (keys, masks)
    })
    .map_err(member_fault_to_wire)?
    else {
        phase.stop();
        return Ok(CheckedReferrers {
            target_in_engine,
            target_keys: BTreeSet::new(),
            counts: BTreeMap::new(),
        });
    };

    let mut candidates: BTreeSet<&str> = BTreeSet::new();
    for path in engine.link_candidates(&masks) {
        if path != target {
            candidates.insert(path);
        }
    }
    for path in engine.lock_holders() {
        if path != target {
            candidates.insert(path);
        }
    }

    let mut counts = ReferrerCounts::new();
    for src in candidates {
        let _ = model::catalog::scan(engine, src, |doc| {
            add_doc_referrers(&engine.index, src, doc, target, &mut counts);
        })
        .map_err(member_fault_to_wire)?;
    }

    phase.stop();
    Ok(CheckedReferrers {
        target_in_engine,
        target_keys,
        counts,
    })
}

/// Flock-held verification against `root_before`.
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
    if root_before.0 == engine.at_fingerprint.0 {
        return Ok(ReferrerCheck::Ready(to_referrers(&checked.counts)));
    }
    // Target was not parsed in `engine` (e.g., created right after warm):
    // re-warm outside the lock so `target_keys` and the base scan include it.
    if !checked.target_in_engine {
        return Ok(ReferrerCheck::DriftRetry);
    }

    // Collect the exact movers between `engine.leaves` and `door_cache` at
    // `root_before` under one bounded memo hold.
    let moves = {
        let mut memo = fs::lock_within(door_cache, Some(DOOR_COOKIE_TIMEOUT))
            .map_err(|e| warm_err_to_wire(&e))?;
        let Ok(memo_root) = memo.overlay_root() else {
            return Ok(ReferrerCheck::DriftRetry);
        };
        if memo_root.0 != root_before.0 {
            return Ok(ReferrerCheck::DriftRetry);
        }
        memo.leaf_delta(&engine.leaves)
    };

    if moves.len() > MAX_DRIFT_FILES {
        return Ok(ReferrerCheck::DriftRetry);
    }

    // Build authoritative `target_keys` from `before_doc` (guaranteed fresh by
    // `if_file_rev` CAS). If `target` itself drifted since `engine` warmed,
    // fall back to re-warm so `engine.index` reflects its current aliases.
    let mut target_keys = BTreeSet::new();
    target_keys.insert(model::basename_lc(target));
    for alias in model::doc_aliases(before_doc) {
        target_keys.insert(alias);
    }
    if target_keys != checked.target_keys {
        return Ok(ReferrerCheck::DriftRetry);
    }

    let mut moved_paths: BTreeSet<String> = BTreeSet::new();
    let mut updated_docs: Vec<(String, model::Document)> = Vec::new();
    for (rel, digest_opt) in moves {
        let Some(rel_str) = rel.to_str() else {
            // Non-UTF-8 paths cannot be addressed by wire links or resolved in
            // `CorpusIndex`.
            continue;
        };
        if rel_str == target {
            return Ok(ReferrerCheck::DriftRetry);
        }
        // Any drifted file sharing a basename or prior alias with `target`
        // could alter `CorpusIndex::resolve_linkpath` tie-breaks for unchanged
        // files -> re-warm outside the lock.
        if target_keys.contains(&model::basename_lc(rel_str)) {
            return Ok(ReferrerCheck::DriftRetry);
        }
        if let Some(old_aliases) = engine.aliases_of(rel_str)
            && old_aliases.iter().any(|a| target_keys.contains(a))
        {
            return Ok(ReferrerCheck::DriftRetry);
        }
        moved_paths.insert(rel_str.to_owned());

        let Some(expected_digest) = digest_opt else {
            continue;
        };
        let Ok(bytes) = std::fs::read(root.0.join(&rel)) else {
            return Ok(ReferrerCheck::DriftRetry);
        };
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
        updated_docs.push((rel_str.to_owned(), doc));
    }

    let mut merged: ReferrerCounts = checked
        .counts
        .iter()
        .filter(|((src, _, _), _)| !moved_paths.contains(src))
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    for (src, doc) in &updated_docs {
        add_doc_referrers(&engine.index, src, doc, target, &mut merged);
    }
    Ok(ReferrerCheck::Ready(to_referrers(&merged)))
}

fn add_doc_referrers(
    index: &model::CorpusIndex,
    src: &str,
    doc: &model::Document,
    target: &str,
    counts: &mut ReferrerCounts,
) {
    if src == target {
        return;
    }
    for b in query::backlinks_in_doc(index, src, doc, target) {
        let kind = match b.kind {
            query::BacklinkKind::Wikilink => ReferrerKind::Wikilink,
            query::BacklinkKind::Embed => ReferrerKind::Embed,
        };
        *counts.entry((b.path, kind, None)).or_insert(0) += 1;
    }
    let pins = query::lock_pin_referrers_in_doc(index, src, doc, target);
    if pins > 0 {
        *counts
            .entry((src.to_owned(), ReferrerKind::Pin, None))
            .or_insert(0) += u64::try_from(pins).unwrap_or(u64::MAX);
    }
    for key in query::frontmatter_referrers_in_doc(index, src, doc, target) {
        *counts
            .entry((src.to_owned(), ReferrerKind::Frontmatter, Some(key)))
            .or_insert(0) += 1;
    }
}

fn to_referrers(counts: &ReferrerCounts) -> Vec<Referrer> {
    counts
        .iter()
        .map(|((path, kind, key), &count)| Referrer {
            path: path.clone(),
            kind: *kind,
            key: key.clone(),
            count,
        })
        .collect()
}

fn member_fault_to_wire(fault: model::catalog::MemberFault) -> Box<ErrorBody> {
    let mut err = ErrorBody::new(if fault.is_transient() {
        ErrorCode::WorkspaceBusy
    } else {
        ErrorCode::IoError
    });
    err.message = Some(fault.to_string());
    Box::new(err)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::state::StateStore;
    use wire::{NodeRev, Path as WirePath};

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

    fn resident_registry(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        std::fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(64 << 20),
            crate::raw_store::RawStore::new(&home.join("backing")).unwrap(),
        ));
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host))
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
        let cache = write_door_memo(&registry, &ws).unwrap();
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
            ReferrerCheck::Ready(refs) => assert!(refs.is_empty()),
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
}
