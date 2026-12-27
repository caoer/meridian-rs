//! Middleware overlay queries over a pinned [`SqlStore`](super::SqlStore)
//! generation (C1 Unit 6): projects only the pending overlay documents into
//! connection-private `temp.*` tables and shadows `sql.main.*` via `TEMP VIEW`s
//! filtered to `gen <= pinned_gen`.
//!
//! Zero writes touch the persistent `sql.duckdb` file, concurrent appends on
//! `SqlStore` never conflict with an open overlay, and every `ctx.sql` call
//! runs inside `BEGIN → query → ROLLBACK` with [`InstancePolicy::restore_read`]
//! restoring any `SET GLOBAL` mutation.
//!
//! [`SqlRead::open_worktree_overlay`] lays a second checkout of the same corpus
//! over the generation (`docs/wire-contract.md` § A.11.1): the pages that
//! differ, the unchanged pages those move, the checkout's own `.base` plane and
//! its own answer to `link.exclusion`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use duckdb::Connection;
use duckdb::types::Value;

use super::{
    ColMeta, InstancePolicy, Json, ReadGateAbort, SQL_CACHE_CATALOG, SqlRead, SqlStore,
    explain_body_on_conn, manifest::push_resolution_keys, newly_staged_bytes, policy_error,
    query_hash, run_query_until, single_explainable_query, watched,
};
use crate::{
    BaseWalk, ExclusionProbe, Rows, ViewError, collect_base, collect_doc, fill_exclusions,
};

/// Staged payload a worktree overlay loads at a time, so a page's rows are
/// freed before many more pages are parsed.
const WORKTREE_BATCH_BYTES: usize = 8 * 1024 * 1024;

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

/// The further staging tables of a worktree overlay: the checkout's whole
/// `.base` plane, and its answer for each dangling target whose stored
/// `exclusion` it does not share.
const WORKTREE_TABLES_SQL: &str = r"
CREATE TEMP TABLE _ov_exclusion (
    target_raw     TEXT,
    exclusion      TEXT,
    exclusion_path TEXT
);
CREATE TEMP TABLE _ov_base (
    path       TEXT,
    file_rev   TEXT,
    bytes      UBIGINT,
    error      TEXT,
    filters    TEXT,
    properties TEXT,
    extra      TEXT
);
CREATE TEMP TABLE _ov_base_view (
    path    TEXT,
    ord     UBIGINT,
    name    TEXT,
    type    TEXT,
    filters TEXT,
    config  TEXT
);
CREATE TEMP TABLE _ov_base_formula (
    path TEXT,
    ord  UBIGINT,
    name TEXT,
    expr TEXT
);
";

/// The two witnesses a worktree overlay answers in `_meridian_view`.
struct WorktreeStamp<'a> {
    fingerprint: &'a str,
    base_fold: &'a str,
}

/// Build `TEMP VIEW` definitions that shadow `sql.main.*` with the pinned
/// generation (`gen <= pinned_gen`) overlaid by `temp.main._ov_*`.
#[allow(clippy::too_many_lines)]
fn overlay_views_sql(pinned_gen: i64, worktree: Option<&WorktreeStamp<'_>>) -> String {
    let cat = SQL_CACHE_CATALOG;
    let (exclusion, exclusion_join) = if worktree.is_some() {
        let asked = "x.target_raw IS NOT NULL AND l.dest_path IS NULL AND l.dest_root IS NULL";
        (
            format!(
                "CASE WHEN {asked} THEN x.exclusion ELSE l.exclusion END AS exclusion,
           CASE WHEN {asked} THEN x.exclusion_path ELSE l.exclusion_path END AS exclusion_path"
            ),
            "LEFT JOIN temp.main._ov_exclusion x ON l.target_raw = x.target_raw",
        )
    } else {
        ("l.exclusion, l.exclusion_path".to_owned(), "")
    };
    let base_and_stamp = worktree.map_or_else(
        || pinned_base_views_sql(pinned_gen),
        |stamp| worktree_base_views_sql(pinned_gen, stamp),
    );
    format!(
        r"
CREATE TEMP VIEW _ov_doc_superseded AS
    SELECT path, gen FROM {cat}.hist.doc_superseded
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
           l.alias, l.dest_path, l.dest_root, l.dest_root_path,
           {exclusion},
           (l.dest_path IS NOT NULL OR l.dest_root IS NOT NULL) AS resolved,
           l.span_start, l.span_end, l.node_rev, l.candidates
    FROM {cat}.hist.link l
    ANTI JOIN temp.main._ov_doc_superseded d ON l.src_path = d.path AND l.gen = d.gen
    ANTI JOIN temp.main._ov_paths o ON l.src_path = o.path
    {exclusion_join}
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
{base_and_stamp}
"
    )
}

/// The generation's own `.base` relations and stamp.
fn pinned_base_views_sql(pinned_gen: i64) -> String {
    let cat = SQL_CACHE_CATALOG;
    format!(
        r"
CREATE TEMP VIEW _ov_base_superseded AS
    SELECT path, gen FROM {cat}.hist.base_superseded
    WHERE superseded_at <= {pinned_gen};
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

CREATE TEMP VIEW _meridian_view AS
    SELECT fingerprint AS as_of_fingerprint, gen, applied_at, cache_schema_version, base_fold
    FROM {cat}.hist.pin
    WHERE gen > 0 AND gen <= {pinned_gen}
    QUALIFY row_number() OVER (ORDER BY gen DESC) = 1;
"
    )
}

/// The worktree's `.base` relations, whole, and the worktree's stamp.
fn worktree_base_views_sql(pinned_gen: i64, stamp: &WorktreeStamp<'_>) -> String {
    let cat = SQL_CACHE_CATALOG;
    let fingerprint = stamp.fingerprint.replace('\'', "''");
    let base_fold = stamp.base_fold.replace('\'', "''");
    format!(
        r"
CREATE TEMP VIEW base AS SELECT * FROM temp.main._ov_base;
CREATE TEMP VIEW base_view AS SELECT * FROM temp.main._ov_base_view;
CREATE TEMP VIEW base_formula AS SELECT * FROM temp.main._ov_base_formula;
CREATE TEMP VIEW _meridian_view AS
    SELECT '{fingerprint}' AS as_of_fingerprint, gen, applied_at, cache_schema_version,
           '{base_fold}' AS base_fold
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
    #[cfg(test)]
    fail_preplan_rollback: bool,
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

/// Another checkout of the pinned generation's corpus, as its difference.
pub struct WorktreeDelta<'a> {
    /// Pages the checkout carries with other bytes, or that the generation
    /// lacks.
    pub changed: &'a BTreeSet<String>,
    /// Pages of the generation the checkout does not carry.
    pub removed: &'a BTreeSet<String>,
    /// The names the difference adds or takes away: [`name_keys`] of every
    /// page that came or went, and every alias that did.
    pub names: &'a BTreeSet<String>,
    /// Hands the reader the checkout's document at a path: a `changed` page, or
    /// an unchanged one a name in `names` moves.
    pub document: &'a PageReader<'a>,
    /// The checkout's name index and membership.
    pub index: &'a model::CorpusIndex,
    pub corpus: &'a dyn model::catalog::NameCorpus,
    pub mounts: Option<&'a addr::MountSet>,
    /// Answers from the checkout's own files.
    pub exclusion: ExclusionProbe<'a>,
    /// The checkout's whole `.base` plane.
    pub base: &'a BaseWalk<'a>,
    /// The checkout's own fold.
    pub fingerprint: &'a str,
}

/// Calls its second argument with the document at a path.
pub type PageReader<'a> =
    dyn Fn(&str, &mut dyn FnMut(&model::Document)) -> Result<(), ViewError> + 'a;

/// The name keys a page at `path` resolves under, its aliases apart: the key
/// law of [`pages_naming`] and the append lane's affected set.
#[must_use]
pub fn name_keys(path: &str) -> Vec<String> {
    let mut keys = Vec::new();
    push_resolution_keys(path, &mut keys);
    keys
}

impl SqlRead {
    /// Open a [`SqlOverlay`] that answers for another checkout of this read's
    /// corpus (`docs/wire-contract.md` § A.11.1). Pages are read through
    /// `delta.document` one at a time and their rows loaded in batches, so the
    /// memory in use follows one batch and not the difference.
    ///
    /// # Errors
    /// Propagates any `DuckDB` error, retired-policy refusal, or failure to
    /// read a page.
    pub fn open_worktree_overlay(
        &self,
        delta: &WorktreeDelta<'_>,
    ) -> Result<SqlOverlay, ViewError> {
        let conn = self.overlay_connection()?;
        conn.execute_batch(OVERLAY_TABLES_SQL)?;
        conn.execute_batch(WORKTREE_TABLES_SQL)?;
        conn.execute_batch(&overlay_views_sql(
            self.pinned_gen,
            Some(&WorktreeStamp {
                fingerprint: delta.fingerprint,
                base_fold: delta.base.fold,
            }),
        ))?;
        shadow_paths(&conn, delta.changed.iter().chain(delta.removed))?;
        // The staging tables are still empty, so the views now show exactly
        // the unchanged pages.
        let moved = pages_naming(&conn, delta.names)?;
        shadow_paths(&conn, moved.iter())?;
        stage_exclusions(&conn, delta.exclusion)?;

        let mut rows = Rows::default();
        collect_base(delta.base.members, &mut rows);
        append_temp_rows(&conn, "_ov_base", &rows.base)?;
        append_temp_rows(&conn, "_ov_base_view", &rows.base_view)?;
        append_temp_rows(&conn, "_ov_base_formula", &rows.base_formula)?;

        let mut rows = Rows::default();
        let mut seen = [0usize; 14];
        let mut staged = 0usize;
        let flush = |rows: &mut Rows| -> Result<(), ViewError> {
            fill_exclusions(rows, Some(delta.exclusion));
            load_overlay_rows(&conn, rows)?;
            *rows = Rows::default();
            Ok(())
        };
        for path in delta.changed.iter().chain(&moved) {
            (delta.document)(path, &mut |doc| {
                collect_doc(
                    path,
                    doc,
                    delta.index,
                    &mut rows,
                    delta.corpus,
                    delta.mounts,
                );
            })?;
            staged += newly_staged_bytes(&rows, &mut seen);
            if staged >= WORKTREE_BATCH_BYTES {
                flush(&mut rows)?;
                (seen, staged) = ([0; 14], 0);
            }
        }
        flush(&mut rows)?;
        self.overlay_over(conn)
    }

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
        let conn = self.overlay_connection()?;

        let mut rows = Rows::default();
        for (path, doc) in pending {
            collect_doc(path, doc, index, &mut rows, corpus, mounts);
        }
        fill_exclusions(&mut rows, exclusion);

        conn.execute_batch(OVERLAY_TABLES_SQL)?;
        shadow_paths(&conn, pending.keys())?;
        load_overlay_rows(&conn, &rows)?;
        conn.execute_batch(&overlay_views_sql(self.pinned_gen, None))?;
        self.overlay_over(conn)
    }

    /// A further connection to this read's instance, for an overlay to live on.
    fn overlay_connection(&self) -> Result<Connection, ViewError> {
        self.policy.check()?;
        let Some(base_conn) = self.conn.as_ref() else {
            return Err(policy_error("sql read connection already closed"));
        };
        let conn = base_conn.try_clone()?;
        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}"))?;
        Ok(conn)
    }

    /// The overlay whose tables and views are staged on `conn`.
    fn overlay_over(&self, conn: Connection) -> Result<SqlOverlay, ViewError> {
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
            #[cfg(test)]
            fail_preplan_rollback: false,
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
        run: impl FnMut(&Connection, &str) -> Result<T, String>,
    ) -> Result<Result<T, String>, ViewError> {
        self.query_until(sql, &|| false, run)
    }

    /// Run one caller statement as [`SqlRead::run_until`] runs it: the same
    /// rows, cells and error words, interrupted once `gone` answers `true`.
    ///
    /// # Errors
    /// As [`Self::query_with`].
    #[allow(clippy::type_complexity)]
    pub fn run_until(
        &mut self,
        sql: &str,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>, ViewError> {
        let policy = Arc::clone(&self.policy);
        self.query_until(sql, gone, |conn, sql| {
            run_query_until(conn, sql, &|| policy.is_retired() || gone())
        })
    }

    #[cfg(test)]
    pub(crate) fn force_preplan_rollback_fail_for_test(&mut self) {
        self.fail_preplan_rollback = true;
    }

    #[allow(clippy::too_many_lines)]
    fn query_until<T>(
        &mut self,
        sql: &str,
        gone: &(dyn Fn() -> bool + Sync),
        mut run: impl FnMut(&Connection, &str) -> Result<T, String>,
    ) -> Result<Result<T, String>, ViewError> {
        self.policy.check()?;
        let qhash = query_hash(sql);
        self.policy.set_read_query(self.read_id, qhash.clone());
        let stop = || self.policy.is_retired() || gone();
        let Some(conn) = self.conn.as_ref() else {
            return Err(policy_error("sql overlay connection already closed"));
        };
        let mut preplan_rollback_failed = false;
        #[cfg(test)]
        let force_rb_fail = self.fail_preplan_rollback;
        #[cfg(not(test))]
        let force_rb_fail = false;

        let permit_res = InstancePolicy::acquire_read_permit(&self.policy, &stop, || {
            let Some(body) = single_explainable_query(sql) else {
                return true;
            };
            if self.policy.is_retired() || stop() {
                return true;
            }
            let interrupt = conn.interrupt_handle();
            let reads_body = watched(&stop, &|| interrupt.interrupt(), || {
                if conn
                    .execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))
                    .is_err()
                {
                    return true;
                }
                explain_body_on_conn(conn, body)
            });
            let rb_ok = conn.execute_batch("ROLLBACK").is_ok() && !force_rb_fail;
            if !rb_ok {
                preplan_rollback_failed = true;
                return true;
            }
            reads_body
        });
        if preplan_rollback_failed {
            self.spent = true;
            return Err(policy_error("sql overlay pre-plan rollback failed"));
        }
        let permit = match permit_res {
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
                let err = "Interrupt Error: Interrupted!".to_owned();
                self.policy.log_failed_sql(
                    self.read_id,
                    &qhash,
                    self.policy.active_reads(),
                    false,
                    &err,
                );
                return Ok(Err(err));
            }
        };

        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))?;
        let opened = txid(conn);
        let out = run(conn, sql);
        let first_concurrency = permit.concurrency_at_start.max(self.policy.active_reads());
        let held = opened.is_some() && txid(conn) == opened;
        let rolled_back = conn.execute_batch("ROLLBACK").is_ok();
        drop(permit);

        if self.policy.is_retired() {
            return Err(self
                .policy
                .check()
                .expect_err("retired policy always refuses"));
        }

        if let Err(first_err) = &out
            && super::is_memory_limit_message(first_err)
            && !stop()
            && held
            && rolled_back
        {
            let exclusive_permit =
                match InstancePolicy::acquire_exclusive_read_permit(&self.policy, &stop) {
                    Ok(p) => p,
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
                        InstancePolicy::restore_read_with_stop(&self.policy, conn, &stop, false)?;
                        let err = "Interrupt Error: Interrupted!".to_owned();
                        self.policy.log_failed_sql(
                            self.read_id,
                            &qhash,
                            first_concurrency,
                            false,
                            &err,
                        );
                        return Ok(Err(err));
                    }
                };
            InstancePolicy::restore_read_with_stop(&self.policy, conn, &stop, true)?;
            let unmoved = settings_snapshot(conn).is_ok_and(|now| now == self.settings);
            if !unmoved {
                drop(exclusive_permit);
                self.spent = true;
                self.policy.log_failed_sql(
                    self.read_id,
                    &qhash,
                    first_concurrency,
                    false,
                    first_err,
                );
                return Ok(out);
            }
            let retry_span = timing::op::phase("sql.oom_retry");
            conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))?;
            let retry_opened = txid(conn);
            let retry_out = run(conn, sql);
            let retry_held = retry_opened.is_some() && txid(conn) == retry_opened;
            let retry_rb = conn.execute_batch("ROLLBACK").is_ok();
            if self.policy.is_retired() {
                drop(exclusive_permit);
                retry_span.stop_as("sql.oom_retry.err");
                return Err(self
                    .policy
                    .check()
                    .expect_err("retired policy always refuses"));
            }
            let retry_restored =
                InstancePolicy::restore_read_with_stop(&self.policy, conn, &stop, true);
            let retry_unmoved = settings_snapshot(conn).is_ok_and(|now| now == self.settings);
            drop(exclusive_permit);
            retry_restored?;
            if !(retry_held && retry_rb && retry_unmoved) {
                self.spent = true;
            }
            self.policy.check()?;
            match retry_out {
                Ok(val) => {
                    retry_span.stop();
                    self.policy.log_oom_retry_succeeded(
                        self.read_id,
                        &qhash,
                        first_concurrency,
                        first_err,
                    );
                    return Ok(Ok(val));
                }
                Err(retry_err) => {
                    retry_span.stop_as("sql.oom_retry.err");
                    self.policy.log_failed_sql(
                        self.read_id,
                        &qhash,
                        first_concurrency,
                        true,
                        &retry_err,
                    );
                    return Ok(Err(retry_err));
                }
            }
        }

        InstancePolicy::restore_read_with_stop(&self.policy, conn, &stop, false)?;
        let unmoved = settings_snapshot(conn).is_ok_and(|now| now == self.settings);
        if !(held && rolled_back && unmoved) {
            self.spent = true;
        }
        if let Err(ref msg) = out {
            self.policy
                .log_failed_sql(self.read_id, &qhash, first_concurrency, false, msg);
        }
        self.policy.check()?;
        Ok(out)
    }
}

/// Take `paths` out of the pinned generation's arm of every view.
fn shadow_paths<'a>(
    conn: &Connection,
    paths: impl Iterator<Item = &'a String>,
) -> duckdb::Result<()> {
    let mut app = conn.appender_to_catalog_and_db("_ov_paths", "temp", "main")?;
    for path in paths {
        app.append_row([path.as_str()])?;
    }
    app.flush()
}

/// The pages of the views on `conn` with a link, frontmatter link or pin whose
/// target spells one of `names` ([`name_keys`]).
fn pages_naming(conn: &Connection, names: &BTreeSet<String>) -> duckdb::Result<BTreeSet<String>> {
    const TARGETS: &str = "SELECT src_path, target_raw FROM temp.main.link \
         UNION ALL SELECT src_path, target_raw FROM temp.main.frontmatter_link \
         UNION ALL SELECT src_path, object FROM temp.main.lock";
    if names.is_empty() {
        return Ok(BTreeSet::new());
    }
    // The key law is the resolver's lowercase, so it is applied here and never
    // re-spelled in SQL; each distinct target crosses once.
    let mut spelled: Vec<Vec<Value>> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!("SELECT DISTINCT target_raw FROM ({TARGETS})"))?;
        let mut rows = stmt.query([])?;
        let mut keys = Vec::new();
        while let Some(row) = rows.next()? {
            let target: String = row.get(0)?;
            keys.clear();
            push_resolution_keys(&target, &mut keys);
            if keys.iter().any(|key| names.contains(key)) {
                spelled.push(vec![Value::Text(target)]);
            }
        }
    }
    if spelled.is_empty() {
        return Ok(BTreeSet::new());
    }
    conn.execute_batch("CREATE TEMP TABLE _ov_moved_target (target TEXT)")?;
    append_temp_rows(conn, "_ov_moved_target", &spelled)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT src_path FROM ({TARGETS}) \
         WHERE target_raw IN (SELECT target FROM temp.main._ov_moved_target)"
    ))?;
    stmt.query_map([], |row| row.get(0))?.collect()
}

/// Ask `exclusion` again for every dangling target of the views on `conn`, and
/// stage the ones it answers differently from any stored row: pages projected
/// before and after a file came or went hold different answers for one target.
fn stage_exclusions(conn: &Connection, exclusion: ExclusionProbe<'_>) -> duckdb::Result<()> {
    let mut moved: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT target_raw, exclusion, exclusion_path \
             FROM temp.main.link WHERE dest_path IS NULL AND dest_root IS NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let target: String = row.get(0)?;
            let stored: (Option<String>, Option<String>) = (row.get(1)?, row.get(2)?);
            let live =
                exclusion(&target).map_or((None, None), |(path, why)| (Some(why), Some(path)));
            if live != stored {
                let row = vec![
                    Value::Text(target.clone()),
                    crate::opt_text(live.0.as_deref()),
                    crate::opt_text(live.1.as_deref()),
                ];
                moved.insert(target, row);
            }
        }
    }
    let moved: Vec<Vec<Value>> = moved.into_values().collect();
    append_temp_rows(conn, "_ov_exclusion", &moved)
}

fn load_overlay_rows(conn: &Connection, rows: &Rows) -> duckdb::Result<()> {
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
