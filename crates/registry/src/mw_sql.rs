//! The middleware door's `ctx.sql` backend (armed-plane Part A2, § The ctx
//! surface): one `:memory:` projection per overlay world the write door
//! hands in, answering every SELECT that reads that world, rows back as
//! `policy::SqlValue`s.
//!
//! Lives HERE because of the C2 topology law: `view` is a write-only leaf
//! `wire-serve` may not depend on, so the projection half is installed into
//! the door at process startup ([`install`]) by the hosts that already link
//! `view` — the resident daemon and the `mrd` CLI (which depends on this
//! crate). Snapshot-scoped by construction: the projection is built from the
//! given docs and dropped with the door run's world; no later writer is
//! visible.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use model::catalog::DocumentCatalog as _;
use policy::{SqlRow, SqlValue};
use view::duckdb::Connection;
use wire::{ErrorBody, ErrorCode, Recovery};
use wire_serve::middleware::{ResidentSqlSnapshot, ResidentSqlWorld, SqlProjection, SqlWorldError};

/// Install the backend into the write door. Idempotent; call at startup.
pub fn install() {
    wire_serve::middleware::install_sql_backend(build);
}

/// Resident-daemon `ctx.sql` snapshot provider (C1 Unit 6): answers middleware
/// `ctx.sql` queries from the workspace's resident [`view::store::SqlStore`]
/// shadowed by pending bytes in connection-private `temp.*` views, instead of
/// re-parsing the whole domain from disk.
pub(crate) struct ResidentSql<'a> {
    registry: &'a crate::Registry,
    ws: &'a Path,
    cache: &'a wire_serve::write::WriteCache,
    deadline: Option<Instant>,
}

fn deadline_expired() -> SqlWorldError {
    let mut err = ErrorBody::new(ErrorCode::WorkspaceBusy);
    err.message =
        Some("splice deadline elapsed before commit — nothing was committed; retry".to_owned());
    SqlWorldError::Wire(Box::new(err))
}

fn wire_or_fault(err: Box<ErrorBody>) -> SqlWorldError {
    if err.code.recovery() == Recovery::Retry {
        SqlWorldError::Wire(err)
    } else {
        let msg = err
            .message
            .or(err.cause)
            .unwrap_or_else(|| format!("sql store error ({:?})", err.code));
        SqlWorldError::Fault(msg)
    }
}

fn view_err_to_wire(context: &str, err: &view::ViewError) -> Option<Box<ErrorBody>> {
    match err {
        view::ViewError::Busy(reason) => {
            let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
            e.message = Some(format!(
                "{context}: {reason} — nothing was committed; retry"
            ));
            Some(Box::new(e))
        }
        view::ViewError::Io(cause) if model::catalog::is_transient(cause) => {
            let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
            e.message = Some(format!(
                "{context}: {cause} — nothing was committed; transient, retry"
            ));
            Some(Box::new(e))
        }
        _ => None,
    }
}

impl<'a> ResidentSql<'a> {
    #[must_use]
    pub(crate) fn new(
        registry: &'a crate::Registry,
        ws: &'a Path,
        cache: &'a wire_serve::write::WriteCache,
    ) -> Self {
        ResidentSql {
            registry,
            ws,
            cache,
            deadline: None,
        }
    }

    #[must_use]
    pub(crate) fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    fn remaining(&self) -> Result<Option<Duration>, SqlWorldError> {
        let Some(end) = self.deadline else {
            return Ok(None);
        };
        let rem = end.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(deadline_expired());
        }
        Ok(Some(rem))
    }

    /// Reuse a pin only when all of `sync_catalog`'s witnesses are known.
    /// Linked destinations need the catalog's rooted index even when the
    /// ambient head holds. A quiet feed can vouch for the base fold. On an
    /// ordered feed (inotify, or macOS with the `FSEvents` helper) the barrier
    /// proves that the feed holds every earlier edit, not that the memo has
    /// it, so the head counts only once the feed is applied; on an `FSEvents`
    /// stream without the helper currency is to the measured bound of
    /// `node-rev-merkle-spec.md` §6.4.
    fn try_fast_snapshot(&self) -> Result<Option<Box<dyn ResidentSqlSnapshot>>, SqlWorldError> {
        let _ = self.remaining()?;
        let head = {
            let Ok(guard) = self.cache.try_lock() else {
                return Ok(None);
            };
            let mirror = guard.served_mirror();
            let Some(head) = mirror
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
            else {
                return Ok(None);
            };
            head
        };
        let Some(engine) = self.registry.engine_snapshot_nowait(self.ws) else {
            return Ok(None);
        };
        if engine.at_fingerprint.0 != head.0 || !engine.link_roots().is_empty() {
            return Ok(None);
        }
        let Some(feed) = self.registry.live_feed(self.ws) else {
            return Ok(None);
        };
        let barrier_wait = match self.remaining()? {
            Some(rem) => crate::registry::DOOR_COOKIE_TIMEOUT.min(rem),
            None => crate::registry::DOOR_COOKIE_TIMEOUT,
        };
        // A wait cut short by this write's own deadline says nothing about
        // the stream, so it must not put the whole workspace in doubt.
        let full = barrier_wait == crate::registry::DOOR_COOKIE_TIMEOUT;
        #[cfg(test)]
        if let Some(hook) = BEFORE_FAST_SNAPSHOT_BARRIER.take() {
            hook();
        }
        let outcome = if full {
            feed.cookie_barrier(self.ws, barrier_wait)
        } else {
            feed.cookie_probe(self.ws, barrier_wait)
        };
        if outcome != crate::feed::CookieOutcome::Seen {
            let _ = self.remaining()?;
            return Ok(None);
        }
        // Load the post-barrier scope from disk AFTER cookie_barrier/probe so
        // any same-fp edit to a self-ignored `meridian/domain.md` or
        // `mdfs_config.yaml` before the barrier is observed here, then verify
        // `engine`, `memo.overlay_scope()`, and `SqlStore` against it.
        let Ok(scope) = fs::domain::Scope::load(&fs::WorkspaceRoot(self.ws.to_path_buf())) else {
            return Ok(None);
        };
        if engine.index.secondary_prefixes() != scope.domain.secondary_prefixes() {
            return Ok(None);
        }
        // The second look at the feed: a `Seen` from a feed replaced since
        // says nothing about the one that vouched here.
        let quiet_budget = self.remaining()?;
        let quiet = self
            .registry
            .vouched_quiet_under_within(self.ws, &engine.at_fingerprint, &scope, quiet_budget)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    deadline_expired()
                } else {
                    SqlWorldError::Fault(e.to_string())
                }
            })?;
        if !quiet
            || !self
                .registry
                .live_feed(self.ws)
                .is_some_and(|live| Arc::ptr_eq(&live, &feed))
        {
            return Ok(None);
        }
        let crate::feed::PlanePlan::Reuse { value: base, .. } = feed.plan_base_walk(&scope.domain)
        else {
            return Ok(None);
        };
        let Some(store) = self.registry.open_sql_store(self.ws) else {
            return Ok(None);
        };
        let Ok(guard) = store.try_lock() else {
            return Ok(None);
        };
        if guard.is_retired() {
            return Ok(None);
        }
        let Ok(Some(pin)) = guard.pin() else {
            return Ok(None);
        };
        if pin.fingerprint != head.0
            || !base.complete
            || pin.base_fold.as_deref() != Some(base.fold.as_str())
            || guard.committed_secondary_prefixes().ok().as_deref()
                != Some(scope.domain.secondary_prefixes())
        {
            return Ok(None);
        }
        let Ok(read) = guard.begin_held_read(&store) else {
            return Ok(None);
        };
        drop(guard);
        Ok(Some(Box::new(ResidentSnapshot {
            read,
            head: wire::Root(head.0),
            engine,
        })))
    }
}

impl ResidentSqlWorld for ResidentSql<'_> {
    fn open_snapshot(&self) -> Result<Option<Box<dyn ResidentSqlSnapshot>>, SqlWorldError> {
        if let Some(fast) = self.try_fast_snapshot()? {
            return Ok(Some(fast));
        }
        let rem = self.remaining()?;
        // §3.2 cold gate: a cold workspace rebuilds in the background and
        // refuses retryable `corpus_warming` instead of running a whole-corpus
        // build inline inside the write door's deadline.
        let cold_wait = rem.map_or(crate::registry::COLD_BUILD_WAIT, |r| {
            crate::registry::COLD_BUILD_WAIT.min(r)
        });
        match self
            .registry
            .cold_gate_within(self.ws, cold_wait)
            .map_err(|e| wire_or_fault(crate::server::warm_err_to_wire(&e)))?
        {
            crate::registry::ColdGate::Serve => {}
            crate::registry::ColdGate::Warming => {
                let mut e = ErrorBody::new(ErrorCode::CorpusWarming);
                e.message = Some(
                    "the drawer is still warming: this workspace has no resident corpus engine \
                     yet (cold start), and the whole-corpus rebuild is running in the \
                     background — nothing was committed; transient, retry"
                        .to_owned(),
                );
                return Err(SqlWorldError::Wire(Box::new(e)));
            }
            crate::registry::ColdGate::Failed(cause) => {
                return Err(SqlWorldError::Fault(format!(
                    "the background drawer rebuild failed: {cause}"
                )));
            }
        }
        let (engine, read) = crate::sql_op::warm_and_open_read_for_middleware_until(
            self.registry,
            self.ws,
            self.deadline,
        )
        .map_err(wire_or_fault)?;
        if read.pinned_gen() <= 0 || read.fingerprint() != engine.at_fingerprint.0 {
            return Err(SqlWorldError::Fault(format!(
                "middleware sql snapshot pin mismatch: pinned_gen={} read_fp={} engine_fp={}",
                read.pinned_gen(),
                read.fingerprint(),
                engine.at_fingerprint.0,
            )));
        }
        Ok(Some(Box::new(ResidentSnapshot {
            read,
            head: wire::Root(engine.at_fingerprint.0.clone()),
            engine,
        })))
    }
}

/// One pinned snapshot of the resident query store, reusable across middleware
/// rows of one evaluation attempt.
struct ResidentSnapshot {
    read: view::store::SqlRead,
    head: wire::Root,
    engine: Arc<crate::engine::WorkspaceEngine>,
}

/// Minimal `NameCorpus` combining the resident engine with pending overlay
/// documents for link resolution on pending docs.
#[derive(Debug)]
struct OverlayNameCorpus<'a> {
    engine: &'a crate::engine::WorkspaceEngine,
    pending: &'a BTreeMap<String, Arc<model::Document>>,
}

impl model::catalog::NameCorpus for OverlayNameCorpus<'_> {
    fn contains(&self, root: Option<&addr::MountName>, path: &str) -> bool {
        match root {
            None => self.pending.contains_key(path) || self.engine.revision(path).is_some(),
            Some(_) => false,
        }
    }

    fn root_index(&self, _root: &addr::MountName) -> Option<&model::CorpusIndex> {
        None
    }
}

impl ResidentSnapshot {
    fn toggled_secondary_names(
        &self,
        index: &model::CorpusIndex,
        base_secondary: &[String],
        next_secondary: &[String],
    ) -> std::collections::BTreeSet<String> {
        let mut names = index.secondary_toggle_affected_keys(base_secondary, next_secondary);
        names.extend(
            self.engine
                .index
                .secondary_toggle_affected_keys(base_secondary, next_secondary),
        );
        names
    }
}

impl ResidentSqlSnapshot for ResidentSnapshot {
    fn head(&self) -> &wire::Root {
        &self.head
    }

    fn overlay(
        &self,
        pending: &BTreeMap<String, Arc<model::Document>>,
    ) -> Result<Box<dyn SqlProjection>, SqlWorldError> {
        let projecting = timing::phase("mw.sql.project");
        let base_secondary = self.engine.index.secondary_prefixes();
        let pending_secondary = pending
            .get(model::DOMAIN_CONFIG_PATH)
            .map(|doc| model::secondary_prefixes_from_doc(doc));
        let secondary_changed = pending_secondary
            .as_deref()
            .is_some_and(|next| next != base_secondary);
        let needs_overlay_index = secondary_changed
            || pending.iter().any(|(path, doc)| {
                if self.engine.revision(path).is_none() {
                    return true;
                }
                let new_aliases = model::doc_aliases(doc);
                let old_aliases = self
                    .engine
                    .pin_read(path)
                    .ok()
                    .flatten()
                    .and_then(|lease| lease.document().ok().map(model::doc_aliases));
                old_aliases.as_deref() != Some(new_aliases.as_slice())
            });
        let owned_index = if needs_overlay_index {
            let mut idx = (*self.engine.index).clone();
            for (path, doc) in pending {
                if let Some(old_aliases) = self
                    .engine
                    .pin_read(path)
                    .ok()
                    .flatten()
                    .and_then(|lease| lease.document().ok().map(model::doc_aliases))
                {
                    idx.remove_aliases(path, &old_aliases);
                }
                idx.insert(path, doc);
            }
            Some(idx)
        } else {
            None
        };
        let index_ref = owned_index.as_ref().unwrap_or(&self.engine.index);
        let toggled_names = pending_secondary
            .as_deref()
            .filter(|_| secondary_changed)
            .map_or_else(std::collections::BTreeSet::new, |next| {
                self.toggled_secondary_names(index_ref, base_secondary, next)
            });
        let corpus = OverlayNameCorpus {
            engine: &self.engine,
            pending,
        };
        let read_doc =
            |path: &str, read: &mut dyn FnMut(&model::Document)| -> Result<(), view::ViewError> {
                let absent = || std::io::Error::other(format!("no member {path:?} to project"));
                let lease = self
                    .engine
                    .pin_read(path)
                    .and_then(|lease| lease.ok_or_else(absent))
                    .map_err(view::ViewError::Io)?;
                read(lease.document().map_err(view::ViewError::Io)?);
                Ok(())
            };
        let overlay = self
            .read
            .open_overlay_with_moved(
                pending,
                index_ref,
                &corpus,
                None,
                None,
                &toggled_names,
                (!toggled_names.is_empty()).then_some(&read_doc as &view::store::PageReader<'_>),
            )
            .map_err(|e| {
                view_err_to_wire("cannot open middleware sql overlay", &e)
                    .map_or_else(|| SqlWorldError::Fault(e.to_string()), SqlWorldError::Wire)
            })?;
        projecting.stop();
        Ok(Box::new(ResidentProjection {
            overlay,
            wire_error: None,
        }))
    }
}

struct ResidentProjection {
    overlay: view::store::SqlOverlay,
    wire_error: Option<Box<ErrorBody>>,
}

impl SqlProjection for ResidentProjection {
    fn query(&mut self, query: &str) -> Result<Vec<SqlRow>, String> {
        self.wire_error = None;
        let querying = timing::phase("mw.sql.query");
        let out = self.overlay.query_with(query, select).map_err(|e| {
            if let Some(wire_err) = view_err_to_wire("cannot query middleware sql overlay", &e) {
                self.wire_error = Some(wire_err);
            }
            e.to_string()
        })?;
        querying.stop();
        out
    }

    fn spent(&self) -> bool {
        self.overlay.spent()
    }

    fn take_wire_error(&mut self) -> Option<Box<ErrorBody>> {
        self.wire_error.take()
    }
}

/// One overlay world's projection: the built database, the name it is the
/// default database under, and the instance as a connection with no session
/// state sees it at build ([`instance`]).
struct Projection {
    conn: Connection,
    database: String,
    instance: Vec<String>,
    /// An earlier call left the database changed past its rollback.
    spent: bool,
}

/// Project `docs` once; the door keeps the answer for every `ctx.sql` that
/// reads the same world.
fn build(docs: &model::Docs) -> Result<Box<dyn SqlProjection>, String> {
    let projecting = timing::phase("mw.sql.project");
    let conn = view::build_memory(docs, "middleware-overlay").map_err(|e| e.to_string())?;
    // The same extension door as the two sql lanes (card
    // sql-extension-ddl-escapes-rollback-lane): a caller-SQL door that admits
    // third-party extension code while the others refuse it would make the
    // DOOR, not the statement, decide what the contract means. Three doors,
    // one law.
    view::store::apply_extension_gate(&conn).map_err(|e| e.to_string())?;
    // Every lane's spill budget (card sql-spill-config-lockout), at the
    // absolute home `mrd sql`'s `:memory:` lane uses: no drawer here either.
    view::store::apply_spill_containment(&conn, &std::env::temp_dir().join("mrd-sql-spill"))
        .map_err(|e| e.to_string())?;
    let database = conn
        .query_row("SELECT current_database()", [], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| e.to_string())?;
    let instance = instance(&conn)?;
    projecting.stop();
    Ok(Box::new(Projection {
        conn,
        database,
        instance,
        spent: false,
    }))
}

impl SqlProjection for Projection {
    /// One `ctx.sql` call on a fresh connection, so no session state of an
    /// earlier call is in force, inside `BEGIN → statement → ROLLBACK`, so its
    /// DML and DDL end with it.
    ///
    /// What a rollback cannot undo leaves the call's answer standing and
    /// marks the projection [`spent`](SqlProjection::spent):
    ///
    /// - text that ended the call's transaction itself — `prepare` runs every
    ///   statement before the last, so `COMMIT; DELETE …; BEGIN; SELECT 1`
    ///   commits the `DELETE`. The projection database's transaction id, read
    ///   before and after the text, tells.
    /// - a moved instance setting (`SET GLOBAL`, an extension's settings): the
    ///   settings a fresh connection sees differ from the build's.
    fn query(&mut self, query: &str) -> Result<Vec<SqlRow>, String> {
        let querying = timing::phase("mw.sql.query");
        let conn = self.conn.try_clone().map_err(|e| e.to_string())?;
        conn.execute_batch("BEGIN").map_err(|e| e.to_string())?;
        let opened = txid(&conn, &self.database);
        let rows = select(&conn, query)?;
        let held = opened.is_some() && txid(&conn, &self.database) == opened;
        let rolled_back = conn.execute_batch("ROLLBACK").is_ok();
        drop(conn);
        let unmoved = instance(&self.conn).is_ok_and(|now| now == self.instance);
        if !(held && rolled_back && unmoved) {
            self.spent = true;
        }
        querying.stop();
        Ok(rows)
    }

    fn spent(&self) -> bool {
        self.spent
    }
}

/// The projection database's open transaction id (`txid_current()`, its
/// start timestamp), read with that database as the default again — a `USE`
/// in the caller's text moves the default for this connection.
fn txid(conn: &Connection, database: &str) -> Option<u64> {
    conn.execute_batch(&format!("USE \"{database}\"")).ok()?;
    conn.query_row("SELECT txid_current()", [], |row| row.get::<_, u64>(0))
        .ok()
}

/// The instance state no transaction holds, as a new connection with no
/// session state sees it: every setting's value, whatever its scope label.
fn instance(conn: &Connection) -> Result<Vec<String>, String> {
    let probe = conn.try_clone().map_err(|e| e.to_string())?;
    let mut stmt = probe
        .prepare(
            "SELECT name || ' = ' || coalesce(value::VARCHAR, 'NULL') \
             FROM duckdb_settings() ORDER BY name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<String>, _>>()
        .map_err(|e| e.to_string())
}

/// Run one statement and convert its rows.
fn select(conn: &Connection, query: &str) -> Result<Vec<SqlRow>, String> {
    let mut stmt = conn.prepare(query).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let names: Vec<String> = {
        let stmt_ref = rows
            .as_ref()
            .ok_or_else(|| "no result statement".to_owned())?;
        (0..stmt_ref.column_count())
            .map(|i| {
                stmt_ref
                    .column_name(i)
                    .map_or_else(|_| format!("col{i}"), String::clone)
            })
            .collect()
    };
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let mut cells = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            let value = row.get_ref(i).map_or(SqlValue::Null, cell);
            cells.push((name.clone(), value));
        }
        out.push(cells);
    }
    Ok(out)
}

/// One cell to the closed [`SqlValue`] scalar surface. Anything without a
/// scalar arm (blobs, intervals, nested types) renders as text — rows are
/// facts for a predicate, not a serialization format.
fn cell(v: view::duckdb::types::ValueRef<'_>) -> SqlValue {
    use view::duckdb::types::ValueRef;
    match v {
        ValueRef::Null => SqlValue::Null,
        ValueRef::Boolean(b) => SqlValue::Bool(b),
        ValueRef::TinyInt(i) => SqlValue::Int(i64::from(i)),
        ValueRef::SmallInt(i) => SqlValue::Int(i64::from(i)),
        ValueRef::Int(i) => SqlValue::Int(i64::from(i)),
        ValueRef::BigInt(i) => SqlValue::Int(i),
        ValueRef::UTinyInt(i) => SqlValue::Int(i64::from(i)),
        ValueRef::USmallInt(i) => SqlValue::Int(i64::from(i)),
        ValueRef::UInt(i) => SqlValue::Int(i64::from(i)),
        ValueRef::UBigInt(i) => {
            i64::try_from(i).map_or(SqlValue::Text(i.to_string()), SqlValue::Int)
        }
        ValueRef::Float(f) => SqlValue::Float(f64::from(f)),
        ValueRef::Double(f) => SqlValue::Float(f),
        ValueRef::Text(bytes) => SqlValue::Text(String::from_utf8_lossy(bytes).into_owned()),
        other => SqlValue::Text(format!("{other:?}")),
    }
}

#[cfg(test)]
mod tests {
    //! One projection serves every `ctx.sql` of a door run, so a call must
    //! leave it as it found it or say it did not (armed-plane § The ctx
    //! surface).

    use std::sync::Arc;

    use policy::SqlValue;
    use wire_serve::middleware::SqlProjection;

    fn projection() -> Box<dyn SqlProjection> {
        let docs: model::Docs = [
            ("a.md", "---\nstatus: open\n---\n# A\n"),
            ("b.md", "---\nstatus: done\n---\n# B\n"),
        ]
        .into_iter()
        .map(|(path, raw)| {
            let doc = model::candidate_of_body(path, raw.to_owned()).into_document();
            (path.to_owned(), Arc::new(doc))
        })
        .collect();
        super::build(&docs).expect("the projection builds")
    }

    /// The first column of one answer, rendered, in row order.
    fn column(p: &mut dyn SqlProjection, query: &str) -> Vec<String> {
        p.query(query)
            .expect("the query answers")
            .into_iter()
            .map(|row| match &row[0].1 {
                SqlValue::Text(text) => text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn what_a_rollback_undoes_keeps_the_projection() {
        let mut p = projection();
        let open = "SELECT path FROM frontmatter WHERE key = 'status' AND value = 'open'";
        assert_eq!(column(&mut *p, open), ["a.md"]);
        assert!(!p.spent(), "a SELECT leaves the projection as it found it");

        p.query("DELETE FROM frontmatter")
            .expect("DML runs in its call");
        assert_eq!(column(&mut *p, open), ["a.md"], "DML ends with its call");

        p.query("CREATE TABLE scratch AS SELECT 1 AS x")
            .expect("DDL runs in its call");
        assert!(
            p.query("SELECT x FROM scratch").is_err(),
            "DDL ends with its call"
        );

        p.query("SET integer_division = true; SELECT 1 AS x")
            .expect("a session SET runs in its call");
        assert_eq!(
            column(&mut *p, "SELECT 1 / 2 AS h"),
            ["Float(0.5)"],
            "a session SET ends with its call"
        );
        assert!(!p.spent(), "nothing outlived its call");
    }

    #[test]
    fn what_a_rollback_cannot_undo_spends_the_projection() {
        for text in [
            "SET GLOBAL integer_division = true; SELECT 1 / 2 AS h",
            "SET default_order = 'DESC'; SELECT 1 / 2 AS h",
            "COMMIT; DELETE FROM frontmatter; BEGIN; SELECT 1 / 2 AS h",
        ] {
            let mut p = projection();
            p.query(text).expect("the call still answers");
            assert!(p.spent(), "`{text}` spends the projection");
        }
    }

    /// Proof Test 3 (C1 Unit 6): middleware `ctx.sql` running through the
    /// resident daemon (`ResidentDoor` + `ResidentSql`) answers from the
    /// resident `view::store::SqlStore` shadowed by pending bytes in `temp.*`
    /// views — performing ZERO whole-corpus disk parses — on both `splice`
    /// (including secondary rule writes) and `create` (birth middleware).
    #[test]
    fn resident_ctx_sql_uses_sql_store_without_whole_corpus_disk_parse() {
        use policy::armed::Mode;
        use std::collections::BTreeMap;
        use wire::{Edit, EditShape, Path, PutAt, SecRef};
        use wire_serve::write::{CreateArgs, ResidentDoor, SpliceArgs, create_with_cache, splice};

        let home = tempfile::tempdir().expect("registry home");
        let ws_dir = tempfile::tempdir().expect("workspace");
        let canonical = workspace::canonicalize(ws_dir.path()).expect("canonicalize");
        let root = fs::WorkspaceRoot(canonical.clone());

        let write_page = |rel: &str, bytes: &str| {
            let full = canonical.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, bytes).unwrap();
        };

        write_page("tasks/handoff.md", "---\nstatus: open\n---\n# Handoff\n");
        write_page("agents/a1.md", "---\nreports-to: old-leader\n---\n# a1\n");
        write_page("agents/a2.md", "---\nreports-to: old-leader\n---\n# a2\n");
        write_page("agents/a3.md", "---\nreports-to: other\n---\n# a3\n");
        for i in 0..10 {
            write_page(
                &format!("notes/n{i}.md"),
                &format!("---\ntag: bg\n---\n# N{i}\n"),
            );
        }

        // Middleware rule on `tasks/**` queries BOTH the pending modified
        // target (`status = 'review'`) AND existing corpus docs (`agents/*`),
        // then stamps self and repoints matching agents.
        let rule_src = "\
def middleware(ctx):
    if ctx.op == \"create\":
        self_rows = ctx.sql(\"SELECT value FROM frontmatter WHERE path = '\" + ctx.after.path + \"' AND key = 'kind'\")
        bg_rows = ctx.sql(\"SELECT COUNT(*) AS n FROM frontmatter WHERE key = 'tag' AND value = 'bg'\")
        set_field(path = ctx.after.path, key = \"seen_kind\", value = str(self_rows[0][\"value\"]))
        set_field(path = ctx.after.path, key = \"bg_count\", value = str(bg_rows[0][\"n\"]))
        return
    self_status = ctx.sql(\"SELECT value FROM frontmatter WHERE path = '\" + ctx.after.path + \"' AND key = 'status'\")
    set_field(path = ctx.after.path, key = \"pending_seen\", value = str(self_status[0][\"value\"]))
    rows = ctx.sql(\"SELECT path FROM frontmatter WHERE key = 'reports-to' AND value = 'old-leader' ORDER BY path\")
    for row in rows:
        set_field(path = row[\"path\"], key = \"reports-to\", value = \"new-leader\")
";
        let rule_page = format!(
            "---\ntags: [type/rule, rules/middleware]\nid: 000-resident-sql\npaths:\n  - tasks/**\n---\n\n\
             # 000-resident-sql\n\n```starlark\n{rule_src}```\n"
        );
        write_page("rules/resident-sql.md", &rule_page);
        let pages = [(
            "rules/resident-sql.md",
            rule_page.as_str(),
            "000-resident-sql",
            Mode::Block,
        )];
        let index =
            policy::RuleIndex::discover(pages.iter().map(|(p, bytes, ..)| policy::PageRef {
                layer: policy::ScopeLayer::Workspace,
                page: p,
                bytes,
            }));
        let source: BTreeMap<String, String> = pages
            .iter()
            .map(|(p, bytes, ..)| ((*p).to_string(), (*bytes).to_string()))
            .collect();
        let artifact = policy::armed::arm(
            &index,
            &policy::armed::ArmRoot::workspace(),
            pages
                .iter()
                .map(|(_, bytes, id, mode)| policy::armed::ArmRequest {
                    id: policy::RuleId::parse(id).expect("legal id"),
                    mode: *mode,
                    attested_rev: policy::page_rev(bytes),
                }),
            &source,
            policy::CheckLimits::default(),
        )
        .expect("arm rule")
        .render();
        write_page(fs::domain::ARMED_RULES_PATH, &artifact);
        write_page(fs::domain::ATTESTED_MARKER_PATH, "");

        let registry = crate::Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            home.path().join("cache"),
            Vec::new(),
        );
        let ring = registry.ring(&canonical);
        let cache = registry.domain_cache(&canonical);
        let plane = crate::ring::DoorPlane::new(&registry, &root, &ring, &cache);
        let observe = || plane.chain_head();
        let sql_world = super::ResidentSql::new(&registry, &canonical, &cache);

        // The committed projection omits a2 from the matching rows. Only an
        // entry-current splice can repoint both agents.
        write_page("agents/a2.md", "---\nreports-to: other\n---\n# a2\n");
        crate::sql_op::serve_warm(&registry, &canonical, "SELECT 1").unwrap();
        write_page("agents/a2.md", "---\nreports-to: old-leader\n---\n# a2\n");
        registry.warm_generation(&canonical).unwrap();
        let holder = registry.hold_sql_writer_until_borrowed(&canonical);
        let parses_before = wire_serve::middleware::disk_parse_count();
        let out = splice(
            &root,
            Some(&plane),
            &SpliceArgs {
                premises: Vec::new(),
                id: None,
                origin: wire_serve::guard::Origin::InProcess,
                path: Path("tasks/handoff.md".into()),
                actor: Some("agent:unit6".into()),
                now: None,
                receipt: None,
                if_root: None,
                dry: false,
                force: false,
                edits: vec![Edit {
                    target: SecRef::FmKey {
                        fm_key: "status".into(),
                    },
                    edit: EditShape::Put {
                        at: PutAt::Upsert,
                        text: "review".into(),
                    },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
                pin: None,
                fields: BTreeMap::default(),
            },
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: Some(&sql_world),
                feed: None,
            }),
        )
        .expect("resident-sql splice commits");
        holder.join().unwrap();

        assert_eq!(
            wire_serve::middleware::disk_parse_count(),
            parses_before,
            "resident ctx.sql must NOT perform a whole-corpus disk parse"
        );
        assert!(
            registry.open_sql_store(&canonical).is_some(),
            "resident SqlStore was opened and used to serve ctx.sql"
        );

        let handoff = std::fs::read_to_string(canonical.join("tasks/handoff.md")).unwrap();
        assert!(handoff.contains("status: review"), "{handoff}");
        assert!(
            handoff.contains("pending_seen: review"),
            "ctx.sql saw pending overlay bytes of the spliced file: {handoff}"
        );
        assert!(
            std::fs::read_to_string(canonical.join("agents/a1.md"))
                .unwrap()
                .contains("reports-to: new-leader")
        );
        assert!(
            std::fs::read_to_string(canonical.join("agents/a2.md"))
                .unwrap()
                .contains("reports-to: new-leader")
        );
        assert!(
            std::fs::read_to_string(canonical.join("agents/a3.md"))
                .unwrap()
                .contains("reports-to: other")
        );
        let delta = out.committed.expect("splice delta").delta;
        let delta_paths: Vec<&str> = delta.files.iter().map(|f| f.path.0.as_str()).collect();
        assert_eq!(
            delta_paths,
            vec!["tasks/handoff.md", "agents/a1.md", "agents/a2.md"]
        );

        // Birth middleware `ctx.sql` through the same resident store: sees the
        // newborn's pending bytes AND the warm corpus, with 0 disk parses.
        write_page("notes/new.md", "---\ntag: bg\n---\n# Extra\n");
        registry.warm_generation(&canonical).unwrap();
        let holder = registry.hold_sql_writer_until_borrowed(&canonical);
        let _created = create_with_cache(
            &root,
            Some(&plane),
            &CreateArgs {
                id: None,
                path: Path("tasks/born.md".into()),
                body: "---\nkind: epic\n---\n# Born\n".into(),
                actor: Some("agent:unit6".into()),
                now: None,
                if_root: None,
                dry: false,
                fields: BTreeMap::default(),
                props: BTreeMap::default(),
            },
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: Some(&sql_world),
                feed: None,
            }),
        )
        .expect("resident-sql create commits");
        holder.join().unwrap();

        assert_eq!(
            wire_serve::middleware::disk_parse_count(),
            parses_before,
            "resident birth ctx.sql must NOT perform a whole-corpus disk parse"
        );
        let born = std::fs::read_to_string(canonical.join("tasks/born.md")).unwrap();
        assert!(born.contains("seen_kind: epic"), "{born}");
        assert!(
            born.contains("bg_count: \"11\"") || born.contains("bg_count: 11"),
            "{born}"
        );
    }

    /// P2 #1 (`sql_op.rs:520`): when another caller advances the workspace and
    /// syncs the `SqlStore` while `ResidentSql::open_snapshot` is waiting on
    /// the store mutex, `open_snapshot` retries and opens the newer generation
    /// instead of returning a `Superseded` error.
    #[test]
    fn p2_middleware_open_snapshot_retries_when_superseded() {
        use wire_serve::middleware::ResidentSqlWorld;

        let home = tempfile::tempdir().expect("home");
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let registry = Arc::new(crate::Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        let ws_dir = tempfile::tempdir().expect("workspace");
        let ws = workspace::canonicalize(ws_dir.path()).expect("canonicalize");
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();

        let store = registry.sql_store(&ws).unwrap();
        let mut guard = store.lock().unwrap();
        // Mutate `a.md` so `try_fast_snapshot` cannot match (it would fail
        // `try_lock` anyway) and the worker enters `warm_and_open_read`.
        std::fs::write(ws.join("a.md"), "# v1b\n").unwrap();

        let reg_t = Arc::clone(&registry);
        let ws_t = ws.clone();
        let handle = std::thread::spawn(move || {
            let cache_t = reg_t.domain_cache(&ws_t);
            let world = super::ResidentSql::new(&reg_t, &ws_t, &cache_t);
            let snap = world
                .open_snapshot()
                .expect("open_snapshot must retry on Superseded")
                .expect("snapshot present");
            snap.head().0.clone()
        });

        // Wait until `open_snapshot` warms `v1b` and blocks on the store mutex.
        std::thread::sleep(std::time::Duration::from_millis(200));

        // Advance workspace to `v2` and sync the store to `v2`.
        std::fs::write(ws.join("a.md"), "# v2 newer\n").unwrap();
        let (_, live) = registry.warm_generation(&ws).unwrap();
        let generation: &dyn model::catalog::DocumentCatalog = live.as_ref();
        let corpus = model::catalog::RootedCatalog::ambient(generation);
        guard
            .sync_catalog(
                generation,
                &corpus,
                None,
                None,
                &live.at_fingerprint.0,
                None,
            )
            .unwrap();
        guard.record_synced_seq(live.generation_seq());
        registry.record_sql_synced_seq(&ws, live.generation_seq());
        drop(guard);

        let snap_head = handle.join().unwrap();
        assert_eq!(snap_head, live.at_fingerprint.0);
    }

    /// Pending edits to an existing `meridian/domain.md` that toggle `secondary:`
    /// must rebuild the overlay index and reproject both pending AND unchanged
    /// corpus pages whose link/pin resolution moved under middleware `ctx.sql`.
    #[test]
    fn resident_overlay_applies_pending_domain_secondary_edit_to_pending_and_unchanged_pages() {
        use std::collections::BTreeMap;
        use wire_serve::middleware::ResidentSqlWorld;

        let home = tempfile::tempdir().expect("home");
        let cache_dir = home.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let registry = Arc::new(crate::Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        let ws_dir = tempfile::tempdir().expect("workspace");
        let ws = workspace::canonicalize(ws_dir.path()).expect("canonicalize");

        let write_page = |rel: &str, bytes: &str| {
            let full = ws.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, bytes).unwrap();
        };
        let parse_doc = |raw: &str| Arc::new(model::build(raw.to_owned(), syntax::parse(raw)));

        write_page("live/a1b2c3d4/a1b2c3d4.md", "# Live\n");
        write_page("past/a1/a1b2c3d4/a1b2c3d4.md", "# Older\n");
        write_page("past/a1/a1b2c3d4/note.md", "See [[a1b2c3d4]].\n");
        write_page(
            "tasks/t1.md",
            "---\ntype: task\nowner: \"[[a1b2c3d4]]\"\n---\n# T1\n\nRef [[a1b2c3d4]].\n",
        );
        write_page("meridian/domain.md", "---\nversion: 2\n---\n# Domain\n");

        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        let domain_cache = registry.domain_cache(&ws);
        let world = super::ResidentSql::new(&registry, &ws, &domain_cache);
        let snap = world.open_snapshot().unwrap().unwrap();

        // Pending modifies existing `meridian/domain.md` (adding `secondary: ["past/"]`)
        // and existing `past/a1/a1b2c3d4/note.md`, while `tasks/t1.md` stays unchanged.
        let mut pending: BTreeMap<String, Arc<model::Document>> = BTreeMap::new();
        pending.insert(
            model::DOMAIN_CONFIG_PATH.to_owned(),
            parse_doc("---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n"),
        );
        pending.insert(
            "past/a1/a1b2c3d4/note.md".to_owned(),
            parse_doc("Updated: see [[a1b2c3d4]].\n"),
        );

        let mut ov = snap.overlay(&pending).expect("open overlay");
        // Pending page resolves to live copy unambiguously.
        assert_eq!(
            column(
                &mut *ov,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
            ),
            ["live/a1b2c3d4/a1b2c3d4.md"]
        );
        assert_eq!(
            column(
                &mut *ov,
                "SELECT COALESCE(candidates::VARCHAR, 'NULL') FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
            ),
            ["NULL"]
        );
        // Unchanged corpus page `tasks/t1.md` is also reprojected to the live copy.
        assert_eq!(
            column(
                &mut *ov,
                "SELECT dest_path FROM link WHERE src_path='tasks/t1.md'"
            ),
            ["live/a1b2c3d4/a1b2c3d4.md"]
        );
        assert_eq!(
            column(
                &mut *ov,
                "SELECT dest_path FROM frontmatter_link WHERE src_path='tasks/t1.md'"
            ),
            ["live/a1b2c3d4/a1b2c3d4.md"]
        );
        drop(ov);
        drop(snap);

        // Reverse toggle: commit `secondary: ["past/"]`, then pending removes it.
        write_page(
            "meridian/domain.md",
            "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
        );
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        let snap2 = world.open_snapshot().unwrap().unwrap();
        let mut pending_remove: BTreeMap<String, Arc<model::Document>> = BTreeMap::new();
        pending_remove.insert(
            model::DOMAIN_CONFIG_PATH.to_owned(),
            parse_doc("---\nversion: 2\n---\n# Domain\n"),
        );
        let mut ov2 = snap2.overlay(&pending_remove).expect("open overlay 2");
        assert_eq!(
            column(
                &mut *ov2,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
            ),
            ["past/a1/a1b2c3d4/a1b2c3d4.md"]
        );
    }

    /// PR #765 R2 P1 #3 (`mw_sql.rs:142-208`): if a self-ignored
    /// `meridian/domain.md` toggles `secondary:` at the SAME fingerprint right
    /// as `try_fast_snapshot` enters its cookie barrier, `try_fast_snapshot`
    /// MUST reject the stale pre-toggle snapshot (returning `None`) and
    /// `open_snapshot` MUST fall back to a full sync seeing the new prefixes.
    #[test]
    fn try_fast_snapshot_rejects_same_fp_secondary_toggle_racing_barrier() {
        use std::collections::BTreeMap;
        use wire_serve::middleware::ResidentSqlWorld;

        let home = tempfile::tempdir().expect("home");
        let cache_dir = home.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let registry = Arc::new(crate::Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        let ws_dir = tempfile::tempdir().expect("workspace");
        let ws = workspace::canonicalize(ws_dir.path()).expect("canonicalize");

        let write_page = |rel: &str, bytes: &str| {
            let full = ws.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, bytes).unwrap();
        };
        write_page("live/a1b2c3d4/a1b2c3d4.md", "# Live\n");
        write_page("past/a1/a1b2c3d4/a1b2c3d4.md", "# Older\n");
        write_page("past/a1/a1b2c3d4/note.md", "See [[a1b2c3d4]].\n");
        write_page(
            "meridian/domain.md",
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\n---\n# Domain\n",
        );

        registry.register(&ws);
        registry.warm_or_build(&ws).unwrap();
        crate::sql_op::serve_warm(&registry, &ws, "SELECT 1").unwrap();
        assert!(
            registry.live_feed(&ws).is_some(),
            "test requires a live feed so try_fast_snapshot reaches cookie_barrier"
        );

        let domain_cache = registry.domain_cache(&ws);
        let world = super::ResidentSql::new(&registry, &ws, &domain_cache);

        // Baseline: without any toggle, fast snapshot succeeds.
        assert!(
            world.try_fast_snapshot().unwrap().is_some(),
            "baseline steady state should take the fast snapshot"
        );

        // Toggle `secondary: ["past/"]` in the self-ignored `meridian/domain.md`
        // right before `cookie_barrier`, and re-baseline the memo via
        // `currency_refresh` (same corpus fingerprint, memo Trusted again with
        // updated `overlay_scope`, while `engine` and `store` are still at `[]`).
        let ws_hook = ws.clone();
        let reg_hook = Arc::clone(&registry);
        super::BEFORE_FAST_SNAPSHOT_BARRIER.set(Some(Box::new(move || {
            std::fs::write(
                ws_hook.join("meridian/domain.md"),
                "---\nversion: 2\nignore:\n  - \"meridian/**\"\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
            )
            .unwrap();
            reg_hook
                .currency_refresh(&ws_hook, crate::registry::DOOR_COOKIE_TIMEOUT)
                .unwrap();
        })));

        let fast = world.try_fast_snapshot().expect("try_fast_snapshot ok");
        assert!(
            fast.is_none(),
            "try_fast_snapshot must reject a same-fp secondary: toggle racing cookie_barrier"
        );

        // Full `open_snapshot` must reproject and serve the live copy.
        let snap = world.open_snapshot().unwrap().unwrap();
        let mut ov = snap.overlay(&BTreeMap::new()).unwrap();
        assert_eq!(
            column(
                &mut *ov,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
            ),
            ["live/a1b2c3d4/a1b2c3d4.md"]
        );
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_FAST_SNAPSHOT_BARRIER: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}
