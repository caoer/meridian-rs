//! Middleware overlay queries over a pinned [`SqlStore`](super::SqlStore)
//! generation (C1 Unit 6): projects only the pending overlay documents into
//! connection-private `temp.*` tables and shadows `sql.main.*` via `TEMP VIEW`s
//! filtered to `gen <= pinned_gen`.
//!
//! Zero writes touch the persistent `sql.duckdb` file, concurrent appends on
//! `SqlStore` never conflict with an open overlay, and every `ctx.sql` call
//! runs inside `BEGIN → query → ROLLBACK` with [`InstancePolicy::restore_read`]
//! restoring any `SET GLOBAL` mutation.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use duckdb::Connection;
use duckdb::types::Value;

use super::{
    InstancePolicy, ReadGateAbort, SQL_CACHE_CATALOG, SqlRead, SqlStore, policy_error, query_hash,
};
use crate::{ExclusionProbe, Rows, ViewError, collect_doc, fill_exclusions};

/// Connection-private `temp.main._ov_*` staging tables matching `main.*`
/// column shapes. No PK/FK/CHECK constraints needed on these tiny 1..N row
/// temp tables; `resolved` stays a virtual generated column on `_ov_link` so
/// `append_listed` matches `build_memory`'s exact column list.
const OVERLAY_TABLES_SQL: &str = r"
CREATE TEMP TABLE _ov_paths (path TEXT);
CREATE TEMP TABLE _ov_doc (
    path       TEXT,
    file_rev   TEXT,
    line_count UINTEGER,
    bytes      UBIGINT
);
CREATE TEMP TABLE _ov_frontmatter (
    path       TEXT,
    ord        UBIGINT,
    key        TEXT,
    value      TEXT,
    span_start UBIGINT,
    span_end   UBIGINT,
    node_rev   TEXT,
    prop_rev   TEXT
);
CREATE TEMP TABLE _ov_section (
    path       TEXT,
    node_seq   UBIGINT,
    hpath      TEXT,
    n          UINTEGER,
    heading    TEXT,
    level      UTINYINT,
    node_rev   TEXT,
    span_start UBIGINT,
    span_end   UBIGINT
);
CREATE TEMP TABLE _ov_link (
    src_path       TEXT,
    seq            UBIGINT,
    kind           TEXT,
    target_raw     TEXT,
    heading        TEXT,
    block          TEXT,
    alias          TEXT,
    dest_path      TEXT,
    dest_root      TEXT,
    dest_root_path TEXT,
    exclusion      TEXT,
    exclusion_path TEXT,
    resolved       BOOLEAN GENERATED ALWAYS AS (dest_path IS NOT NULL OR dest_root IS NOT NULL) VIRTUAL,
    span_start     UBIGINT,
    span_end       UBIGINT,
    node_rev       TEXT,
    candidates     TEXT[]
);
CREATE TEMP TABLE _ov_frontmatter_link (
    src_path   TEXT,
    seq        UBIGINT,
    key        TEXT,
    target_raw TEXT,
    dest_path  TEXT,
    candidates TEXT[]
);
CREATE TEMP TABLE _ov_lock (
    src_path    TEXT,
    seq         UBIGINT,
    object      TEXT,
    dest_path   TEXT,
    arm         TEXT,
    selector    TEXT,
    hpath       TEXT,
    fingerprint TEXT,
    hash        TEXT
);
CREATE TEMP TABLE _ov_tag (
    path       TEXT,
    seq        UBIGINT,
    tag        TEXT,
    span_start UBIGINT,
    span_end   UBIGINT,
    node_rev   TEXT
);
CREATE TEMP TABLE _ov_frontmatter_tag (
    path       TEXT,
    seq        UBIGINT,
    tag        TEXT,
    key        TEXT,
    span_start UBIGINT,
    span_end   UBIGINT,
    node_rev   TEXT
);
CREATE TEMP TABLE _ov_frontmatter_fault (
    path  TEXT,
    line  UBIGINT,
    error TEXT
);
CREATE TEMP TABLE _ov_task (
    path        TEXT,
    seq         UBIGINT,
    checked     BOOLEAN,
    depth       UINTEGER,
    section_seq UBIGINT,
    hpath       TEXT,
    text        TEXT,
    span_start  UBIGINT,
    span_end    UBIGINT,
    node_rev    TEXT
);
CREATE TEMP TABLE _ov_body (
    path        TEXT,
    seq         UBIGINT,
    section_seq UBIGINT,
    hpath       TEXT,
    text        TEXT,
    span_start  UBIGINT,
    span_end    UBIGINT,
    node_rev    TEXT
);
";

/// Build `TEMP VIEW` definitions that shadow `sql.main.*` with the pinned
/// generation (`gen <= pinned_gen`) overlaid by `temp.main._ov_*`.
#[allow(clippy::too_many_lines)]
fn overlay_views_sql(pinned_gen: i64) -> String {
    let cat = SQL_CACHE_CATALOG;
    format!(
        r"
CREATE TEMP VIEW _ov_doc_superseded AS
    SELECT path, gen FROM {cat}.hist.doc_superseded
    WHERE superseded_at <= {pinned_gen};
CREATE TEMP VIEW _ov_base_superseded AS
    SELECT path, gen FROM {cat}.hist.base_superseded
    WHERE superseded_at <= {pinned_gen};

CREATE TEMP VIEW _ov_doc_latest AS
    SELECT d.* FROM {cat}.hist.doc d
    ANTI JOIN temp.main._ov_doc_superseded s ON d.path = s.path AND d.gen = s.gen
    WHERE d.gen <= {pinned_gen};
CREATE TEMP VIEW _ov_doc_kept AS
    SELECT d.* FROM temp.main._ov_doc_latest d
    ANTI JOIN temp.main._ov_paths o ON d.path = o.path
    WHERE NOT d.tombstone;

CREATE TEMP VIEW doc AS
    SELECT path, file_rev, line_count, bytes FROM temp.main._ov_doc_kept
    UNION ALL
    SELECT path, file_rev, line_count, bytes FROM temp.main._ov_doc;

CREATE TEMP VIEW frontmatter AS
    SELECT f.path, f.ord, f.key, f.value, f.span_start, f.span_end, f.node_rev, f.prop_rev
    FROM {cat}.hist.frontmatter f
    ANTI JOIN temp.main._ov_doc_superseded s ON f.path = s.path AND f.gen = s.gen
    ANTI JOIN temp.main._ov_paths o ON f.path = o.path
    WHERE f.gen <= {pinned_gen}
    UNION ALL
    SELECT path, ord, key, value, span_start, span_end, node_rev, prop_rev
    FROM temp.main._ov_frontmatter;

CREATE TEMP VIEW section AS
    SELECT s.path, s.node_seq, s.hpath, s.n, s.heading, s.level, s.node_rev,
           s.span_start, s.span_end
    FROM {cat}.hist.section s
    ANTI JOIN temp.main._ov_doc_superseded d ON s.path = d.path AND s.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON s.path = o.path
    WHERE s.gen <= {pinned_gen}
    UNION ALL
    SELECT path, node_seq, hpath, n, heading, level, node_rev, span_start, span_end
    FROM temp.main._ov_section;

CREATE TEMP VIEW link AS
    SELECT l.src_path, l.seq, l.kind, l.target_raw, l.heading, l.block,
           l.alias, l.dest_path, l.dest_root, l.dest_root_path, l.exclusion,
           l.exclusion_path,
           (l.dest_path IS NOT NULL OR l.dest_root IS NOT NULL) AS resolved,
           l.span_start, l.span_end, l.node_rev, l.candidates
    FROM {cat}.hist.link l
    ANTI JOIN temp.main._ov_doc_superseded d ON l.src_path = d.path AND l.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON l.src_path = o.path
    WHERE l.gen <= {pinned_gen}
    UNION ALL
    SELECT src_path, seq, kind, target_raw, heading, block,
           alias, dest_path, dest_root, dest_root_path, exclusion,
           exclusion_path, resolved, span_start, span_end, node_rev, candidates
    FROM temp.main._ov_link;

CREATE TEMP VIEW frontmatter_link AS
    SELECT f.src_path, f.seq, f.key, f.target_raw, f.dest_path, f.candidates
    FROM {cat}.hist.frontmatter_link f
    ANTI JOIN temp.main._ov_doc_superseded d ON f.src_path = d.path AND f.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON f.src_path = o.path
    WHERE f.gen <= {pinned_gen}
    UNION ALL
    SELECT src_path, seq, key, target_raw, dest_path, candidates
    FROM temp.main._ov_frontmatter_link;

CREATE TEMP VIEW lock AS
    SELECT l.src_path, l.seq, l.object, l.dest_path, l.arm, l.selector, l.hpath,
           l.fingerprint, l.hash
    FROM {cat}.hist.lock l
    ANTI JOIN temp.main._ov_doc_superseded d ON l.src_path = d.path AND l.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON l.src_path = o.path
    WHERE l.gen <= {pinned_gen}
    UNION ALL
    SELECT src_path, seq, object, dest_path, arm, selector, hpath, fingerprint, hash
    FROM temp.main._ov_lock;

CREATE TEMP VIEW tag AS
    SELECT t.path, t.seq, t.tag, t.span_start, t.span_end, t.node_rev
    FROM {cat}.hist.tag t
    ANTI JOIN temp.main._ov_doc_superseded d ON t.path = d.path AND t.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON t.path = o.path
    WHERE t.gen <= {pinned_gen}
    UNION ALL
    SELECT path, seq, tag, span_start, span_end, node_rev
    FROM temp.main._ov_tag;

CREATE TEMP VIEW frontmatter_tag AS
    SELECT f.path, f.seq, f.tag, f.key, f.span_start, f.span_end, f.node_rev
    FROM {cat}.hist.frontmatter_tag f
    ANTI JOIN temp.main._ov_doc_superseded d ON f.path = d.path AND f.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON f.path = o.path
    WHERE f.gen <= {pinned_gen}
    UNION ALL
    SELECT path, seq, tag, key, span_start, span_end, node_rev
    FROM temp.main._ov_frontmatter_tag;

CREATE TEMP VIEW frontmatter_fault AS
    SELECT f.path, f.line, f.error
    FROM {cat}.hist.frontmatter_fault f
    ANTI JOIN temp.main._ov_doc_superseded d ON f.path = d.path AND f.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON f.path = o.path
    WHERE f.gen <= {pinned_gen}
    UNION ALL
    SELECT path, line, error
    FROM temp.main._ov_frontmatter_fault;

CREATE TEMP VIEW task AS
    SELECT t.path, t.seq, t.checked, t.depth, t.section_seq, t.hpath, t.text,
           t.span_start, t.span_end, t.node_rev
    FROM {cat}.hist.task t
    ANTI JOIN temp.main._ov_doc_superseded d ON t.path = d.path AND t.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON t.path = o.path
    WHERE t.gen <= {pinned_gen}
    UNION ALL
    SELECT path, seq, checked, depth, section_seq, hpath, text,
           span_start, span_end, node_rev
    FROM temp.main._ov_task;

CREATE TEMP VIEW body AS
    SELECT b.path, b.seq, b.section_seq, b.hpath, t.text,
           b.span_start, b.span_end, b.node_rev
    FROM {cat}.hist.body b
    ANTI JOIN temp.main._ov_doc_superseded d ON b.path = d.path AND b.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON b.path = o.path
    JOIN {cat}.hist.body_text t USING (body_key)
    WHERE b.gen <= {pinned_gen}
    UNION ALL
    SELECT path, seq, section_seq, hpath, text, span_start, span_end, node_rev
    FROM temp.main._ov_body;

CREATE TEMP VIEW _ov_base_latest AS
    SELECT b.* FROM {cat}.hist.base b
    ANTI JOIN temp.main._ov_base_superseded s ON b.path = s.path AND b.gen = s.gen
    WHERE b.gen <= {pinned_gen};
CREATE TEMP VIEW base AS
    SELECT path, file_rev, bytes, error, filters, properties, extra
    FROM temp.main._ov_base_latest WHERE NOT tombstone;
CREATE TEMP VIEW base_view AS
    SELECT v.path, v.ord, v.name, v.type, v.filters, v.config
    FROM {cat}.hist.base_view v
    ANTI JOIN temp.main._ov_base_superseded b ON v.path = b.path AND v.gen = b.gen
    WHERE v.gen <= {pinned_gen};
CREATE TEMP VIEW base_formula AS
    SELECT f.path, f.ord, f.name, f.expr
    FROM {cat}.hist.base_formula f
    ANTI JOIN temp.main._ov_base_superseded b ON f.path = b.path AND f.gen = b.gen
    WHERE f.gen <= {pinned_gen};

CREATE TEMP VIEW backlink AS
    SELECT dest_path AS path, src_path, kind, alias, NULL::TEXT AS key FROM temp.main.link
    WHERE dest_path IS NOT NULL
    UNION ALL
    SELECT dest_path AS path, src_path, 'frontmatter' AS kind, NULL::TEXT AS alias, key
    FROM temp.main.frontmatter_link WHERE dest_path IS NOT NULL;
CREATE TEMP VIEW dangling AS
    SELECT src_path, target_raw FROM temp.main.link
    WHERE kind IN ('wikilink','embed') AND dest_path IS NULL AND dest_root IS NULL
      AND exclusion IS NULL;
CREATE TEMP VIEW record AS
    SELECT d.path, fm.type, fm.status, fm.owner, fm.session
    FROM temp.main.doc d
    LEFT JOIN (
        SELECT path,
            max(value) FILTER (key = 'type')    AS type,
            max(value) FILTER (key = 'status')  AS status,
            max(value) FILTER (key = 'owner')   AS owner,
            max(value) FILTER (key = 'session') AS session
        FROM temp.main.frontmatter
        WHERE key IN ('type', 'status', 'owner', 'session')
        GROUP BY path
    ) fm USING (path);
CREATE TEMP VIEW tag_all AS
    SELECT path, tag, 'inline'      AS source, span_start, span_end, node_rev FROM temp.main.tag
    UNION ALL
    SELECT path, tag, 'frontmatter' AS source, span_start, span_end, node_rev FROM temp.main.frontmatter_tag;
CREATE TEMP VIEW _meridian_view AS
    SELECT fingerprint AS as_of_fingerprint, gen, applied_at, cache_schema_version, base_fold
    FROM {cat}.hist.pin
    WHERE gen > 0 AND gen <= {pinned_gen}
    QUALIFY row_number() OVER (ORDER BY gen DESC) = 1;
"
    )
}

/// An overlay SQL projection built over a pinned [`SqlStore`] generation:
/// answers `ctx.sql` queries against `gen <= pinned_gen` shadowed by pending
/// documents, without mutating `sql.duckdb` or re-parsing the corpus from disk.
pub struct SqlOverlay {
    conn: Option<Connection>,
    read_id: u64,
    policy: Arc<InstancePolicy>,
    /// Declared after `conn` so `conn` closes before the store handle drops.
    _hold: Option<Arc<Mutex<SqlStore>>>,
    settings: Vec<String>,
    spent: bool,
}

impl Drop for SqlOverlay {
    fn drop(&mut self) {
        self.policy.unregister_read(self.read_id);
        drop(self.conn.take());
    }
}

impl fmt::Debug for SqlOverlay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlOverlay")
            .field("spent", &self.spent)
            .finish_non_exhaustive()
    }
}

impl SqlRead {
    /// The `hist.pin` generation pinned when this read opened.
    #[must_use]
    pub fn pinned_gen(&self) -> i64 {
        self.pinned_gen
    }

    /// Open a connection-private [`SqlOverlay`] over this read's pinned
    /// generation, projecting only `pending` documents into `temp.*` shadow
    /// views.
    ///
    /// # Errors
    /// Propagates any `DuckDB` error or retired-policy refusal.
    pub fn open_overlay(
        &self,
        pending: &BTreeMap<String, Arc<model::Document>>,
        index: &model::CorpusIndex,
        corpus: &dyn model::catalog::NameCorpus,
        mounts: Option<&addr::MountSet>,
        exclusion: Option<ExclusionProbe<'_>>,
    ) -> Result<SqlOverlay, ViewError> {
        self.policy.check()?;
        let Some(base_conn) = self.conn.as_ref() else {
            return Err(policy_error("sql read connection already closed"));
        };
        let conn = base_conn.try_clone()?;
        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}"))?;

        let mut rows = Rows::default();
        for (path, doc) in pending {
            collect_doc(path, doc, index, &mut rows, corpus, mounts);
        }
        fill_exclusions(&mut rows, exclusion);

        conn.execute_batch(OVERLAY_TABLES_SQL)?;
        load_overlay_rows(&conn, pending, &rows)?;
        conn.execute_batch(&overlay_views_sql(self.pinned_gen))?;

        let settings = settings_snapshot(&conn)?;
        let interrupt = conn.interrupt_handle();
        let read_id = self.policy.register_read(&interrupt, None);
        let overlay = SqlOverlay {
            conn: Some(conn),
            read_id,
            policy: Arc::clone(&self.policy),
            _hold: self.hold.clone(),
            settings,
            spent: false,
        };
        self.policy.check()?;
        Ok(overlay)
    }
}

impl SqlOverlay {
    /// Whether an earlier call left this overlay connection altered past its
    /// rollback (moved session/global settings, committed transaction, or
    /// failed rollback).
    #[must_use]
    pub fn spent(&self) -> bool {
        self.spent
    }

    /// Run one middleware SQL query inside `BEGIN → run → ROLLBACK`, restoring
    /// any global settings changed by the query.
    ///
    /// # Errors
    /// A retired/draining store or `DuckDB` connection failure is a
    /// [`ViewError`]; the query callback's own error returns `Ok(Err(msg))`.
    pub fn query_with<T>(
        &mut self,
        sql: &str,
        run: impl FnOnce(&Connection, &str) -> Result<T, String>,
    ) -> Result<Result<T, String>, ViewError> {
        self.policy.check()?;
        self.policy.set_read_query(self.read_id, query_hash(sql));
        let stop = || self.policy.is_retired();
        let permit = match InstancePolicy::acquire_read_permit(&self.policy, &stop) {
            Ok(permit) => permit,
            Err(ReadGateAbort::Retired) => {
                return Err(self
                    .policy
                    .check()
                    .expect_err("retired policy always refuses"));
            }
            Err(ReadGateAbort::Draining) => {
                return Err(policy_error(
                    "sql cache is draining for compaction or close; retry",
                ));
            }
            Err(ReadGateAbort::Interrupted) => {
                return Ok(Err("Interrupt Error: Interrupted!".to_owned()));
            }
        };

        let Some(conn) = self.conn.as_ref() else {
            return Err(policy_error("sql overlay connection already closed"));
        };
        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))?;
        let opened = txid(conn);
        let out = run(conn, sql);
        let held = opened.is_some() && txid(conn) == opened;
        let rolled_back = conn.execute_batch("ROLLBACK").is_ok();
        drop(permit);

        if self.policy.is_retired() {
            return Err(self
                .policy
                .check()
                .expect_err("retired policy always refuses"));
        }
        InstancePolicy::restore_read(&self.policy, conn)?;
        let unmoved = settings_snapshot(conn).is_ok_and(|now| now == self.settings);
        if !(held && rolled_back && unmoved) {
            self.spent = true;
        }
        self.policy.check()?;
        Ok(out)
    }
}

fn load_overlay_rows(
    conn: &Connection,
    pending: &BTreeMap<String, Arc<model::Document>>,
    rows: &Rows,
) -> duckdb::Result<()> {
    if !pending.is_empty() {
        let mut app = conn.appender_to_catalog_and_db("_ov_paths", "temp", "main")?;
        for path in pending.keys() {
            app.append_row([path.as_str()])?;
        }
        app.flush()?;
    }
    append_temp_rows(conn, "_ov_doc", &rows.doc)?;
    append_temp_rows(conn, "_ov_frontmatter", &rows.frontmatter)?;
    append_temp_rendered(conn, "_ov_section", rows.section.len(), |i| {
        rows.section_row(i)
    })?;
    if !rows.link.is_empty() {
        crate::append_listed(
            conn,
            "temp.main",
            "_ov_link",
            crate::LINK_SCALAR_COLS,
            None,
            &rows.link,
        )?;
    }
    if !rows.frontmatter_link.is_empty() {
        crate::append_listed(
            conn,
            "temp.main",
            "_ov_frontmatter_link",
            crate::FRONTMATTER_LINK_SCALAR_COLS,
            None,
            &rows.frontmatter_link,
        )?;
    }
    append_temp_rows(conn, "_ov_lock", &rows.lock)?;
    append_temp_rows(conn, "_ov_tag", &rows.tag)?;
    append_temp_rows(conn, "_ov_frontmatter_tag", &rows.frontmatter_tag)?;
    append_temp_rows(conn, "_ov_frontmatter_fault", &rows.frontmatter_fault)?;
    append_temp_rendered(conn, "_ov_task", rows.task.len(), |i| rows.task_row(i))?;
    append_temp_rendered(conn, "_ov_body", rows.body.len(), |i| rows.body_row(i))?;
    Ok(())
}

fn append_temp_rows(conn: &Connection, table: &str, rows: &[Vec<Value>]) -> duckdb::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut app = conn.appender_to_catalog_and_db(table, "temp", "main")?;
    for row in rows {
        app.append_row(duckdb::appender_params_from_iter(row.iter()))?;
    }
    app.flush()
}

fn append_temp_rendered(
    conn: &Connection,
    table: &str,
    n: usize,
    row: impl Fn(usize) -> Vec<Value>,
) -> duckdb::Result<()> {
    if n == 0 {
        return Ok(());
    }
    let mut app = conn.appender_to_catalog_and_db(table, "temp", "main")?;
    for i in 0..n {
        app.append_row(duckdb::appender_params_from_iter(row(i).iter()))?;
    }
    app.flush()
}

fn txid(conn: &Connection) -> Option<u64> {
    conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}"))
        .ok()?;
    conn.query_row("SELECT txid_current()", [], |row| row.get::<_, u64>(0))
        .ok()
}

fn settings_snapshot(conn: &Connection) -> duckdb::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name || ' = ' || coalesce(value::VARCHAR, 'NULL') \
         FROM duckdb_settings() ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}
