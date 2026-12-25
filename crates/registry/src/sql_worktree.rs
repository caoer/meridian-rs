//! The `sql_worktree` op (`docs/wire-contract.md` § A.11.1): SQL answered over
//! another checkout of a held workspace, from the workspace's own projection
//! with the pages that differ laid over it.
//!
//! The checkout is read and nothing of it is kept: no workspace, no watch, no
//! engine, no cache. The overlay is connection-private and goes with the call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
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
    let reading = Reading::take(registry, ws, worktree)?;
    serve_reading(registry, ws, reading, queries, caller_left, peer_pid)
}

/// Answer `queries` over a checkout already read. The generation is taken here
/// and synced at once: a sync to one older than the store's would put back what
/// another caller has published since, and a store read held open while a tree
/// is read keeps the store's compaction waiting.
fn serve_reading(
    registry: &Registry,
    ws: &Path,
    mut reading: Reading,
    queries: &[String],
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    if reading.over_limit {
        return Ok(over_limit(reading.fingerprint, reading.differing));
    }
    let (_, engine) = registry
        .warm_generation(ws)
        .map_err(|e| crate::server::warm_err_to_wire(&e))?;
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
    let Some(held) = held else {
        return Err(io_error("the caller left before the sync".to_owned()));
    };
    let difference = Difference::between(&mut reading, &engine)?;
    if difference.over_limit {
        return Ok(over_limit(reading.fingerprint, difference.differing));
    }

    let projecting = timing::op::phase("sql.worktree.project");
    let mut overlay = difference.lay_over(registry, &engine, &held.read, &reading)?;
    projecting.stop();
    let querying = timing::op::phase("sql.query");
    let mut answers = Vec::with_capacity(queries.len());
    for query in queries {
        // A statement that moved state past its rollback spends the
        // overlay; the next one gets a fresh one over the same reading.
        if overlay.spent() {
            overlay = difference.lay_over(registry, &engine, &held.read, &reading)?;
        }
        let result = overlay
            .run_until(query, caller_left)
            .map_err(|e| store_error("cannot query the sql cache", e))?;
        if let Err(ref message) = result
            && view::store::is_memory_limit_message(message)
        {
            return Err(io_error(format!(
                "the held sql store ran out of memory: {message}"
            )));
        }
        answers.push(answer(result));
    }
    querying.stop();
    Ok(ResponseBody::SqlWorktree {
        worktree_fingerprint: reading.fingerprint,
        differing: difference.differing,
        over_limit: false,
        answers,
    })
}

fn over_limit(worktree_fingerprint: String, differing: u64) -> ResponseBody {
    ResponseBody::SqlWorktree {
        worktree_fingerprint,
        differing,
        over_limit: true,
        answers: Vec::new(),
    }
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

/// A checkout as it was read: every member's leaf, and the bytes of those that
/// differed from the generation current when the reading began.
struct Reading {
    root: fs::WorkspaceRoot,
    domain: fs::domain::Domain,
    fingerprint: String,
    leaves: BTreeMap<PathBuf, [u8; 32]>,
    kept: BTreeMap<PathBuf, Vec<u8>>,
    /// The checkout's own `.base` plane.
    base: fs::base::BaseSnapshot,
    differing: u64,
    over_limit: bool,
}

impl Reading {
    /// Read every member of the checkout at `worktree`.
    fn take(registry: &Registry, ws: &Path, worktree: &Path) -> Result<Self, Box<ErrorBody>> {
        let (_, engine) = registry
            .warm_generation(ws)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let root = fs::WorkspaceRoot(worktree.to_path_buf());
        let reading = timing::op::phase("sql.worktree.read");
        let (moved, held) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let snapshot = fs::domain_snapshot_kept(&root, |rel, digest, len| {
            if engine.leaves.get(rel) == Some(digest) {
                return false;
            }
            moved.fetch_add(1, Ordering::Relaxed);
            held.fetch_add(len, Ordering::Relaxed).saturating_add(len) <= DIFFERENCE_LIMIT
        })
        .map_err(|e| io_error(format!("cannot read the worktree: {e}")))?;
        let domain = snapshot.scope.domain;
        let over_limit = held.into_inner() > DIFFERENCE_LIMIT;
        // Past the limit nothing is projected, so nothing asks for the plane.
        let base = if over_limit {
            fs::base::BaseSnapshot {
                members: Vec::new(),
                fold: String::new(),
                complete: false,
            }
        } else {
            fs::base::base_snapshot_under(&root, &domain)
                .map_err(|e| io_error(format!("cannot walk the base plane: {e}")))?
        };
        reading.stop();
        let gone = gone(&engine, &snapshot.leaves).len();
        Ok(Self {
            root,
            domain,
            fingerprint: snapshot.root.0,
            leaves: snapshot.leaves,
            kept: snapshot.kept.into_iter().collect(),
            base,
            differing: u64::try_from(moved.into_inner() + gone).unwrap_or(u64::MAX),
            over_limit,
        })
    }

    /// The bytes of a member at its leaf: kept when it was read, or read again
    /// when the workspace has moved away from it since.
    fn bytes(&mut self, rel: &Path, leaf: &[u8; 32]) -> Result<Vec<u8>, Box<ErrorBody>> {
        if let Some(bytes) = self.kept.remove(rel) {
            return Ok(bytes);
        }
        let refuse = |why: String| {
            io_error(format!(
                "cannot read the worktree: {}: {why}",
                rel.display()
            ))
        };
        let bytes = fs::read_member_nofollow(&self.root.0, rel)
            .map_err(|e| refuse(e.to_string()))?
            .ok_or_else(|| refuse("it left while it was read".to_owned()))?;
        if model::leaf_digest(&bytes) != *leaf {
            return Err(refuse("it changed while it was read".to_owned()));
        }
        Ok(bytes)
    }
}

/// The members of `engine` that `leaves` lacks.
fn gone(engine: &WorkspaceEngine, leaves: &BTreeMap<PathBuf, [u8; 32]>) -> Vec<String> {
    engine
        .leaves
        .keys()
        .filter(|rel| !leaves.contains_key(*rel))
        .filter_map(|rel| rel.to_str().map(str::to_owned))
        .collect()
}

/// What a checkout carries differently from a generation.
struct Difference {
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
    /// What `reading` carries differently from `engine`.
    fn between(reading: &mut Reading, engine: &WorkspaceEngine) -> Result<Self, Box<ErrorBody>> {
        let leaves = std::mem::take(&mut reading.leaves);
        let gone = gone(engine, &leaves);
        let mut differing = gone.len();
        let mut held = 0usize;
        let mut kept: Vec<(String, Vec<u8>)> = Vec::new();
        for (rel, leaf) in &leaves {
            if engine.leaves.get(rel) == Some(leaf) {
                continue;
            }
            differing += 1;
            if held > DIFFERENCE_LIMIT {
                continue;
            }
            let bytes = reading.bytes(rel, leaf)?;
            held = held.saturating_add(bytes.len());
            if let Some(path) = rel.to_str() {
                kept.push((path.to_owned(), bytes));
            }
        }
        let mut out = Difference {
            differing: u64::try_from(differing).unwrap_or(u64::MAX),
            over_limit: held > DIFFERENCE_LIMIT,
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
        reading: &Reading,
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
        let probe = fs::domain::LinkTargetProbe::new(&reading.root, &reading.domain);
        let exclusion = |target: &str| {
            probe
                .resolution(target)
                .map(|(path, why)| (path, why.word().to_owned()))
        };
        let members: Vec<view::BaseMember> = reading
            .base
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
                fold: &reading.base.fold,
            },
            fingerprint: &reading.fingerprint,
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

#[cfg(test)]
mod tests {
    use super::{Reading, serve_reading};
    use crate::Registry;
    use crate::state::StateStore;
    use wire::ResponseBody;

    /// Another caller moves the workspace, and the store with it, while the
    /// worktree is read. The store stays at that newer generation, and the
    /// answer is still the worktree's, for a page that differs only since then.
    #[test]
    fn a_worktree_read_never_moves_the_store_back() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::write(root.join("a.md"), "# old\n").unwrap();
        }
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# new and longer\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        let query = ["SELECT heading FROM section".to_owned()];
        let answer = serve_reading(&registry, &ws, reading, &query, &|| false, None).unwrap();

        let ResponseBody::SqlWorktree {
            answers, differing, ..
        } = answer
        else {
            panic!("not a sql_worktree body: {answer:?}");
        };
        assert_eq!(differing, 1);
        assert_eq!(answers[0].rows, [[serde_json::json!("old")]]);
        let (_, live) = registry.warm_generation(&ws).unwrap();
        let store = registry.sql_store(&ws).unwrap();
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        assert_eq!(
            read.fingerprint(),
            live.at_fingerprint.0,
            "the store went back"
        );
    }

    /// A statement that hits `DuckDB`'s shared-store memory limit inside
    /// `serve_reading` must refuse as a wire `io_error` rather than returning
    /// `ok: true` with `answers[].error` (which callers read as a rule finding
    /// on the worktree).
    #[test]
    fn a_store_memory_refusal_in_serve_reading_returns_io_error() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let (held, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ws = workspace::canonicalize(held.path()).unwrap();
        for root in [ws.as_path(), wt.path()] {
            std::fs::write(root.join("a.md"), "# page\n").unwrap();
        }
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let reading = Reading::take(&registry, &ws, wt.path()).unwrap();
        let query = [
            "SELECT error('failed to allocate data of size 4.0 MiB (26.9 MiB/27.0 MiB used)')"
                .to_owned(),
        ];
        let err = serve_reading(&registry, &ws, reading, &query, &|| false, None)
            .expect_err("memory refusal must not come back as ok:true answers[].error");
        assert_eq!(err.code, wire::ErrorCode::IoError);
        assert!(
            err.message
                .as_deref()
                .is_some_and(|m| m.contains("ran out of memory")),
            "unexpected message: {:?}",
            err.message
        );
    }
}
