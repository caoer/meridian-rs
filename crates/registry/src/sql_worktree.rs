//! The `sql_worktree` op (`docs/wire-contract.md` § A.11.1): SQL answered over
//! another checkout of a held workspace, from the workspace's own projection
//! with the pages that differ laid over it.
//!
//! The checkout is read and nothing of it is kept: no workspace, no watch, no
//! engine, no cache. The overlay is connection-private and goes with the call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use model::catalog::{DocumentCatalog as _, NameCorpus};
use view::ViewError;
use view::store::{SqlOverlay, SqlRead, WorktreeDelta, name_keys};
use wire::{ErrorBody, ErrorCode, ResponseBody, SqlAnswer, SqlCol};

use crate::Registry;
use crate::engine::WorkspaceEngine;
use crate::sql_op::{io_error, store_error};

/// Member bytes of difference past which the op answers `over_limit` instead
/// of projecting: they are held for the length of the call.
const DIFFERENCE_LIMIT: usize = 64 * 1024 * 1024;

/// Pages parsed at a time while their names are read, wide enough for
/// `fs::build_corpus` to spread over its workers.
const PARSE_BATCH: usize = 256;

/// Answer `queries` over the checkout at `worktree`.
pub(crate) fn serve(
    registry: &Registry,
    ws: &Path,
    worktree: &Path,
    queries: &[String],
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    if !worktree.is_absolute() || !worktree.is_dir() {
        let mut error = ErrorBody::new(ErrorCode::BadPath);
        error.path = Some(wire::Path(worktree.display().to_string()));
        error.message = Some("`worktree` must be the absolute path of a directory".to_owned());
        return Err(Box::new(error));
    }
    crate::server::cold_gate_wire(registry, ws)?;
    let (_, engine) = registry
        .warm_generation(ws)
        .map_err(|e| crate::server::warm_err_to_wire(&e))?;

    let root = fs::WorkspaceRoot(worktree.to_path_buf());
    let reading = timing::op::phase("sql.worktree.read");
    let difference = Difference::read(&root, &engine, DIFFERENCE_LIMIT)?;
    reading.stop();
    if difference.over_limit {
        return Ok(ResponseBody::SqlWorktree {
            worktree_fingerprint: difference.fingerprint,
            differing: difference.differing,
            over_limit: true,
            answers: Vec::new(),
        });
    }

    let held = {
        // The append is everyone's and runs to its end, as `sql`'s does.
        let _finish = fs::caller::hold();
        crate::sql_op::with_appender(registry, ws, &engine, |append, complete| {
            crate::sql_op::sync_and_open_read(
                registry,
                ws,
                append,
                caller_left,
                peer_pid,
                false,
                complete,
            )
        })?
    };
    let answers = match held {
        // The caller is gone, and so is whoever would read the answers.
        None => Vec::new(),
        Some(held) => {
            let projecting = timing::op::phase("sql.worktree.project");
            let base = fs::base::base_snapshot_under(&root, &difference.domain)
                .map_err(|e| io_error(format!("cannot walk the base plane: {e}")))?;
            let mut overlay = difference.lay_over(registry, &engine, &held.read, &root, &base)?;
            projecting.stop();
            let querying = timing::op::phase("sql.query");
            let mut answers = Vec::with_capacity(queries.len());
            for query in queries {
                // A statement that moved state past its rollback spends the
                // overlay; the next one gets a fresh one over the same reading.
                if overlay.spent() {
                    overlay = difference.lay_over(registry, &engine, &held.read, &root, &base)?;
                }
                answers.push(answer(
                    overlay
                        .run_until(query, caller_left)
                        .map_err(|e| store_error("cannot query the sql cache", e))?,
                ));
            }
            querying.stop();
            answers
        }
    };
    Ok(ResponseBody::SqlWorktree {
        worktree_fingerprint: difference.fingerprint,
        differing: difference.differing,
        over_limit: false,
        answers,
    })
}

type Rows = (Vec<view::store::ColMeta>, Vec<Vec<serde_json::Value>>);

fn answer(result: Result<Rows, String>) -> SqlAnswer {
    let (columns, rows, error) = match result {
        Ok((columns, rows)) => (columns, rows, None),
        Err(message) => (Vec::new(), Vec::new(), Some(message)),
    };
    SqlAnswer {
        columns: columns
            .into_iter()
            .map(|c| SqlCol {
                name: c.name,
                ty: c.ty,
            })
            .collect(),
        row_count: u64::try_from(rows.len()).unwrap_or(u64::MAX),
        rows,
        error,
    }
}

/// What a checkout carries differently from a generation.
struct Difference {
    fingerprint: String,
    domain: fs::domain::Domain,
    differing: u64,
    over_limit: bool,
    /// The bytes of every page to project from the checkout.
    pages: BTreeMap<String, Vec<u8>>,
    /// The keys of `pages`.
    changed: BTreeSet<String>,
    /// Pages of the generation that answer no row in the checkout.
    removed: BTreeSet<String>,
    /// Names and aliases that came or went.
    names: BTreeSet<String>,
    /// The checkout's name index.
    index: model::CorpusIndex,
    /// The mount roots the checkout's pages can address.
    roots: BTreeSet<addr::MountName>,
}

impl Difference {
    /// Read every member of `root` and keep what differs from `engine`.
    fn read(
        root: &fs::WorkspaceRoot,
        engine: &WorkspaceEngine,
        limit: usize,
    ) -> Result<Self, Box<ErrorBody>> {
        let (moved, held) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let snapshot = fs::domain_snapshot_kept(root, |rel, digest, len| {
            if engine.leaves.get(rel) == Some(digest) {
                return false;
            }
            moved.fetch_add(1, Ordering::Relaxed);
            held.fetch_add(len, Ordering::Relaxed).saturating_add(len) <= limit
        })
        .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
        let gone: Vec<String> = engine
            .leaves
            .keys()
            .filter(|rel| !snapshot.leaves.contains_key(*rel))
            .filter_map(|rel| rel.to_str().map(str::to_owned))
            .collect();
        let mut out = Difference {
            fingerprint: snapshot.root.0,
            domain: snapshot.scope.domain,
            differing: u64::try_from(moved.into_inner() + gone.len()).unwrap_or(u64::MAX),
            over_limit: held.into_inner() > limit,
            pages: BTreeMap::new(),
            changed: BTreeSet::new(),
            removed: BTreeSet::new(),
            names: BTreeSet::new(),
            index: (*engine.index).clone(),
            roots: engine.link_roots(),
        };
        if out.over_limit {
            return Ok(out);
        }
        for path in gone {
            out.remove(engine, path);
        }
        let kept: Vec<(String, Vec<u8>)> = snapshot
            .kept
            .into_iter()
            .filter_map(|(rel, bytes)| Some((rel.to_str()?.to_owned(), bytes)))
            .collect();
        for batch in kept.chunks(PARSE_BATCH) {
            let (_, docs, unserved) = fs::build_corpus(batch.to_vec());
            for (path, doc) in &docs {
                out.put(engine, path, doc);
            }
            // A member that is not text serves no rows, here as in a build.
            for path in unserved.into_keys() {
                out.remove(engine, path);
            }
        }
        out.pages = kept
            .into_iter()
            .filter(|(path, _)| out.changed.contains(path))
            .collect();
        Ok(out)
    }

    fn put(&mut self, engine: &WorkspaceEngine, path: &str, doc: &model::Document) {
        let current = model::doc_aliases(doc);
        if engine.revision(path).is_some() {
            let prior = engine.aliases_of(path).unwrap_or_default().into_owned();
            let (old, new): (BTreeSet<_>, BTreeSet<_>) = (
                prior.iter().cloned().collect(),
                current.iter().cloned().collect(),
            );
            self.names.extend(old.symmetric_difference(&new).cloned());
            self.index.replace_aliases(path, &prior, current);
        } else {
            self.names.extend(name_keys(path));
            self.names.extend(current);
            self.index.insert_ordered(path, doc);
        }
        self.roots.extend(model::catalog::link_roots(doc));
        self.changed.insert(path.to_owned());
    }

    fn remove(&mut self, engine: &WorkspaceEngine, path: String) {
        if engine.revision(&path).is_none() {
            return;
        }
        let aliases = engine.aliases_of(&path).unwrap_or_default().into_owned();
        self.names.extend(name_keys(&path));
        self.index.remove_aliases(&path, &aliases);
        self.names.extend(aliases);
        self.removed.insert(path);
    }

    /// Lay this difference over `read`, the pinned generation of `engine`.
    fn lay_over(
        &self,
        registry: &Registry,
        engine: &WorkspaceEngine,
        read: &SqlRead,
        root: &fs::WorkspaceRoot,
        base: &fs::base::BaseSnapshot,
    ) -> Result<SqlOverlay, Box<ErrorBody>> {
        let mounts = wire_serve::mount_corpus::load_mounts_for_from(&self.roots, &|mounted| {
            registry.mounted_corpus(mounted)
        });
        let rooted = mounts.rooted_catalog(engine);
        let corpus = WorktreeNames {
            rooted: &rooted,
            changed: &self.changed,
            removed: &self.removed,
        };
        let probe = fs::domain::LinkTargetProbe::new(root, &self.domain);
        let exclusion = |target: &str| {
            probe
                .resolution(target)
                .map(|(path, why)| (path, why.word().to_owned()))
        };
        let members: Vec<view::BaseMember> = base
            .members
            .iter()
            .map(|m| view::BaseMember {
                path: m.path.clone(),
                bytes: m.bytes.clone(),
            })
            .collect();
        let document = |path: &str, read: &mut dyn FnMut(&model::Document)| {
            if let Some(bytes) = self.pages.get(path) {
                let (_, docs, _) = fs::build_corpus(vec![(path.to_owned(), bytes.clone())]);
                docs.values().for_each(|doc| read(doc));
                return Ok(());
            }
            // An unchanged page: the generation's bytes are the checkout's.
            let absent = || std::io::Error::other(format!("no member {path:?} to project"));
            let lease = engine
                .pin(path)
                .and_then(|lease| lease.ok_or_else(absent))
                .map_err(ViewError::Io)?;
            read(lease.document().map_err(ViewError::Io)?);
            Ok(())
        };
        read.open_worktree_overlay(&WorktreeDelta {
            changed: &self.changed,
            removed: &self.removed,
            names: &self.names,
            document: &document,
            index: &self.index,
            corpus: &corpus,
            mounts: Some(mounts.set()),
            exclusion: &exclusion,
            base: &view::BaseWalk {
                members: &members,
                fold: &base.fold,
            },
            fingerprint: &self.fingerprint,
        })
        .map_err(|e| store_error("cannot project the worktree", e))
    }
}

/// The generation's rooted names with the checkout's membership.
#[derive(Debug)]
struct WorktreeNames<'a> {
    rooted: &'a model::catalog::RootedCatalog<'a>,
    changed: &'a BTreeSet<String>,
    removed: &'a BTreeSet<String>,
}

impl NameCorpus for WorktreeNames<'_> {
    fn contains(&self, root: Option<&addr::MountName>, path: &str) -> bool {
        match root {
            None => {
                self.changed.contains(path)
                    || (!self.removed.contains(path) && self.rooted.contains(None, path))
            }
            Some(_) => self.rooted.contains(root, path),
        }
    }

    fn root_index(&self, root: &addr::MountName) -> Option<&model::CorpusIndex> {
        self.rooted.root_index(root)
    }
}
