//! `sql.duckdb` — the fingerprint-pinned, append-only `DuckDB` cache of the
//! sql projection.
//!
//! One file per root, living in the engine's per-workspace cache drawer. Two
//! namespaces inside it:
//!
//! - **`hist.*`** — append-only base tables: every projection table plus a
//!   `gen BIGINT` (which append wrote the row) and, on `hist.doc` only, a
//!   `tombstone` (the path was removed at that generation). The pin ledger
//!   `hist.pin` is append-only across committed generations (`gen > 0`), and
//!   **the highest committed pin row IS the file's fingerprint pin**, written
//!   in the same transaction as the rows it covers, so the file is always at
//!   exactly one fingerprint. Fresh v18 files carry a `gen = 0` schema
//!   sentinel row in `hist.pin` (excluded by `WHERE gen > 0` in
//!   `main._meridian_view` and [`SqlStore::pin`] and deleted atomically when
//!   gen 1 commits) so pre-v18 binaries safely recreate even an empty v18 file
//!   on downgrade. One table is
//!   NOT generation-keyed: `hist.body_text (body_key, text)` is the
//!   content-addressed chunk store (`docs/body-projection.md` §4) —
//!   insert-if-absent, so unchanged body text is stored once across
//!   generations and paths while `hist.body` carries the narrow per-gen rows
//!   that reference it.
//! - **`main.*`** — the caller-facing latest views, keeping the ephemeral
//!   projection's exact names and column shapes (`doc`, `section`, `link`,
//!   `frontmatter_link`, `lock`, `backlink`, `dangling`, `record`, `tag_all`,
//!   `task`, `frontmatter`, `frontmatter_tag`, `frontmatter_fault`, `tag`) — plus `_meridian_view`, the ONE relation whose
//!   shape deliberately differs (there a singleton table, here a view over the
//!   pin ledger). Append-only `hist.doc_superseded` and `hist.base_superseded`
//!   ledgers record superseded `(path, gen, superseded_at)` pairs so latest
//!   views resolve by `ANTI JOIN` with predicate pushdown instead of a full
//!   `QUALIFY` window sort.
//!
//! Both namespaces are real schemas in ONE catalog, so a caller reading
//! `information_schema` sees `doc`/`section`/`task` TWICE — once per schema.
//! Discovery must stay schema-qualified (`WHERE table_schema = 'main'`, or
//! `GROUP BY table_schema, table_name`); grouping by `table_name` alone merges
//! the two relations into one falsely-doubled column list (card
//! sql-information-schema-doubling).
//!
//! During steady incremental syncs, only `INSERT` runs — no UPDATE, no
//! DELETE (`DuckDB` punishes in-place row edits). Bounded exceptions are the
//! gen-1 removal of the `gen = 0` schema sentinel in `hist.pin`, one-time
//! cold-build clustering of `hist.frontmatter` (on gen 1 when spanning >1 row
//! group, best-effort), and explicit one-way schema upgrades (v17 → v18);
//! otherwise the only compaction is rebuild-and-swap (§ History compaction):
//! the cache is a pure function of the corpus, so deleting the file is always
//! a correct repair.
//!
//! # History compaction
//!
//! `hist` only grows: every append adds a whole new version of each page it
//! re-projects, and every latest view first picks each path's newest version
//! out of all of them. Compaction writes a fresh file beside the store — a
//! cold build, so it holds each page's latest version alone, generations
//! counted from 1 again — and [`SqlStore::swap_in`] renames it over the
//! store's file once no read is open on the old instance. The latest views
//! answer the same rows from either file, both being at the same corpus
//! state; `hist.*` loses every superseded version. When to compact and the
//! build itself are the daemon's (`wire-contract.md` § A.11, history
//! compaction); this module only swaps.
//!
//! # Delta grain (append protocol)
//!
//! The cache is its own manifest: the latest `doc(path, file_rev)` map is a
//! complete `(path, rev)` picture of the pinned state (`file_rev` is the
//! Merkle leaf truncated), so diffing it against the live parsed corpus names
//! added / changed / removed exactly. The store holds that map together with
//! its per-generation discovery facts (aliases, base revisions, rooted link
//! rows, link-target inverted indexes, and committed `hist.body_text` digests)
//! in memory, populating them directly during a cold build or lazily once from
//! an already-populated file, and advancing them by each append it commits
//! (the file has one appender, so nothing else moves it). A store that holds
//! none for the file's current pin generation — just opened, recreated, or
//! after an append that failed — loads them from the file again. When the
//! caller's catalog supplies a generation delta (`changed_paths_since`), diffing
//! inspects only those candidate paths instead of walking every revision;
//! otherwise it diffs against `revisions()`. On top of the content delta, the
//! append re-projects unchanged docs whose **link resolution** the delta can
//! move: a doc appearing, vanishing, or changing its aliases changes what
//! `[[name]]` resolves to in docs that did not move. The affected set is
//! matched through the in-memory inverted index by name key (basename stem +
//! full path key + aliases, lowercased — a deliberate superset of
//! [`model::CorpusIndex`]'s resolution keys), so the latest views stay equal
//! to a fresh build after every append without scanning `main.*` views.
//!
//! # The base plane (`docs/base-projection.md` §7)
//!
//! `.base` members ride the same protocol under their OWN witness: the latest
//! `base(path, file_rev)` map is diffed against the live base walk exactly as
//! `doc(path, file_rev)` is diffed against the live parsed corpus, and an
//! append triggers on EITHER delta — so base motion appends even when the
//! fingerprint did not move. The pin ledger therefore carries `base_fold`
//! beside the fingerprint, and the no-op check reads one row for both.
//!
//! Its affected-set rule runs over ALL link rows, not the dangling ones, and
//! its keys are **case-exact** — separate from the deliberately-lowercased md
//! keys above, because folding them together would reintroduce the
//! case-folding the base floor and the §5.1 mint rule forbid.
//!
//! # Rooted rows
//!
//! A cross-root link's answer lives in ANOTHER root's contents, which no
//! ambient fingerprint covers: a page that links `b:x.md` before root `b`
//! holds it projects unresolved, and `x.md` appearing in `b` moves nothing
//! here. So every sync — before the no-op check — checks the in-memory index
//! of latest rooted rows (`kind` wikilink/embed, a root-separator head)
//! against the corpora it was handed, skipping any mounted root whose
//! `(bound, corpus, root_fingerprint)` witness matches the last sync and
//! re-running the projector's own resolver on any root that moved; a source
//! doc whose answer moved joins the affected set. Such a doc appends at an
//! unchanged fingerprint, as base motion does; a drawer that went stale
//! before this rule heals on its first sync. Only the docs whose answer moved
//! re-project.
//!
//! Disclosed approximations (repair = the rebuild verb): motion OUTSIDE the
//! pinned corpus — mount-table edits under non-rooted rows, and non-md files
//! entering/leaving the `exclusion` domain — moves no fingerprint and
//! therefore triggers no append. **`.base` motion has LEFT that list** (§7),
//! and so have other roots' contents (§ Rooted rows); every other non-md class
//! (`.svg`, `.xlsx`, …) remains approximated, since no snapshot of those
//! exists to diff, and rebuild remains the repair. The `:memory:` lane has no
//! approximation: it re-walks everything per query.
//!
//! # Query lane
//!
//! Every caller query runs `BEGIN → statement → collect → ROLLBACK`
//! ([`SqlStore::query`]): reads are unaffected; DML against hist tables
//! executes, is visible to the caller's own statement, and touches nothing
//! durable (the pinned "writes nothing durable" contract carried into the
//! persistent file — rolled-back DML does not even grow it); DML against a
//! latest view refuses through `DuckDB`'s own `Binder Error`, extended with
//! the remedy (ruling OQ1: the refusal teaches).
//!
//! A transaction is not the whole contract, because two things do not live
//! inside one.
//!
//! **Extension code.** `LOAD` lands on the shared `DatabaseInstance`, and a
//! loaded extension may then write through its own path (duckpgq's `CREATE
//! PROPERTY GRAPH` wrote `sql.main.__duckpgq_internal` durably into the
//! drawer — card `sql-extension-ddl-escapes-rollback-lane`). So the lane also
//! runs no unaudited third-party code: [`apply_extension_gate`] shuts
//! community extensions one-way at open, leaving core extensions, external
//! access and caller `SET`s exactly where the NO-SANDBOX ruling put them.
//! What the rollback cannot undo, the door never admits.
//!
//! **Engine configuration.** A GLOBAL-scope `SET` re-tunes the `DBConfig` the
//! whole instance shares, so a caller's `SET memory_limit='1MB'` used to
//! starve every LATER caller of that root until the daemon restarted (card
//! `sql-set-config-cross-caller-starvation`). The lane now closes each call
//! with [`restore_global_config`]: the caller's `SET` still succeeds and still
//! governs its own call. Failed writer-policy restoration retires the shared
//! instance; sync reopens it after outstanding read handles finish. Append
//! checks the required policy at entry; overlapping caller settings remain
//! shared and can temporarily change native flushing during that append.

mod manifest;
mod overlay;

pub use self::overlay::{PageReader, SqlOverlay, WorktreeDelta, name_keys};

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use duckdb::Connection;
use duckdb::types::Value;
use serde_json::Value as Json;

use self::manifest::{BodyKeySet, Manifest};
use crate::sqltext;
use crate::{BaseWalk, ExclusionProbe, Rows, ViewError, collect_doc, fill_exclusions};

/// The cache file's own payload schema version, recorded in every pin row.
/// Bump it whenever the `hist` DDL or view protocol changes so older binaries
/// never silently append against incompatible views; normally a mismatched
/// file is deleted and cold-rebuilt (with `SCHEMA_SALT` bumped alongside),
/// except where an explicit one-way in-place upgrade path is carried below
/// (currently v17 → v18).
///
/// `2`: `main.dangling` gained `AND exclusion IS NULL`, and the exclusion
/// mint's bare-name fallback changed stamped content for identical corpora —
/// a v1 file would serve pre-ruling rows at the same fingerprint.
///
/// `3`: `hist.frontmatter` gained `prop_rev`; a v2 file's rows cannot answer
/// a key-grain guard question at all.
///
/// `4`: the `card` view became `record`, and `task.text` dropped its
/// list-marker + checkbox prefix — a v3 file's `hist.task` rows carry the
/// marker bytes and would digest differently from a fresh build.
///
/// `5`: `hist.section.hpath` / `hist.task.hpath` became TEXT — the published
/// `[{"h":…},…]` machine address (card sql-hpath-read-grammar); a v4 file's
/// TEXT[] rows would serve the retired spelling.
///
/// `6`: `hist.section.n` added — the occurrence index served as its own column
/// (`wire-contract.md` § A.11); a v5 file's rows carry no such column, so the
/// appender's positional load would land every later column one slot left.
///
/// `7`: the `.base` projection (`docs/base-projection.md`) — three `hist.base*`
/// tables, `hist.link.exclusion_path`, and `hist.pin.base_fold`. A v6 file
/// carries no base rows at all and its `exclusion` content predates the §5.1
/// mint rule.
///
/// `8`: `hist.body` + `hist.body_text` + `main.body` — the content-addressed
/// body projection (`docs/body-projection.md` §4); a v7 file has no chunk
/// rows to serve.
///
/// `9`: `hist.frontmatter_tag` rows for block-sequence `tags:` — the parse
/// moved to `model::fm_tags` and a v8 file holds ZERO rows for every page
/// written that way, pinned to a fingerprint that has not moved and never
/// will. The append delta cannot repair it: the files are unchanged, so
/// nothing re-stages them (card `tag-all-block-form-blindness`).
///
/// `10`: `hist.frontmatter.value` for a block-sequence value under ANY key —
/// `model::fm_value` renders it as flow-style text, and a v9 file holds `''`
/// for every such row (50 of 50 `agents` rows on the fleet corpus), pinned
/// to fingerprints that will not move. Same repair-by-rebuild reasoning as
/// `9` (card `fm-block-list-sql-empty`).
///
/// `11`: `hist.link.dest_path` under `model::pick_source_relative`'s
/// exact-directory sibling pick (#283) — a v10 file holds the prior pick for
/// every unchanged source page, pinned to fingerprints that will not move.
/// Same repair-by-rebuild reasoning as `9` (card `mrd-sql-cache-key`); later
/// resolver changes reach the drawer through `model::RESOLVE_REV`.
///
/// `12`: `hist.frontmatter_fault` + `main.frontmatter_fault` — the strict-YAML
/// verdict per page (`fm_strict`); a v11 file holds no fault rows for pages
/// whose fingerprints will not move. Same repair-by-rebuild reasoning as `9`.
///
/// `13`: `hist.link.candidates` — a v12 file has no such column, so the
/// link load's INSERT names a column the file lacks.
///
/// `14`: `hist.frontmatter_link` + `main.frontmatter_link` — a v13 file holds
/// no frontmatter link rows for pages whose fingerprints will not move. Same
/// repair-by-rebuild reasoning as `9`.
///
/// `15`: `main.backlink` gained `key` and the frontmatter rows — a v14 file
/// carries the body-only view, and views are made with the file.
///
/// `16`: `hist.lock` + `main.lock` — a v15 file holds no pin rows for pages
/// whose fingerprints will not move. Same repair-by-rebuild reasoning as `9`.
/// `17`: the persistent file uses 2,048-row groups so completed groups can
/// leave transaction-local memory before the one pin-last commit. A v16 file
/// has the prior physical row-group layout and must be cold-rebuilt. No hist
/// DDL or projection changed, so that change alone left the drawer's
/// `SCHEMA_SALT` where it stood.
///
/// `18`: append-only `hist.doc_superseded` and `hist.base_superseded` ledgers,
/// `ANTI JOIN` latest views, key-pruned pre-aggregated `main.record`, and
/// best-effort `(key, path, ord)` cold clustering of `hist.frontmatter`. Keeps
/// `SCHEMA_SALT = "s17"` and accepts `17` as a one-way atomic in-place
/// upgrade (stamping a zero-delta v18 pin row) so existing v17 caches upgrade
/// without a blocking cold rebuild; fresh files write an atomic `gen = 0`
/// sentinel row in `hist.pin` (removed on gen-1 commit) so pre-v18 binaries
/// safely recreate even an unpopulated v18 file on downgrade instead of
/// silently corrupting `ANTI JOIN` views.
pub const CACHE_SCHEMA_VERSION: i64 = 18;

const MIGRATABLE_V17_SCHEMA_VERSION: i64 = 17;
const _: () = assert!(
    CACHE_SCHEMA_VERSION == 18,
    "update or remove migrate_v17_to_v18 and the shared s17 sentinel when bumping CACHE_SCHEMA_VERSION"
);

/// The cache file's basename inside the workspace cache drawer (ruling OQ4).
pub const SQL_CACHE_FILENAME: &str = "sql.duckdb";

/// Append-only hist tables + pin ledger.
///
/// No PRIMARY KEY / UNIQUE / FK constraints on hist tables: uniqueness of
/// `(path, gen)` is the single-appender protocol's invariant, not a
/// constraint every bulk load pays for (measured in duckdb-expert: bulk load
/// with a PK 461s vs 121s without).
const CACHE_TABLES_SQL: &str = r"
CREATE SCHEMA hist;
CREATE TABLE hist.doc (
    path       TEXT NOT NULL,
    gen        BIGINT NOT NULL,
    tombstone  BOOLEAN NOT NULL DEFAULT false,
    file_rev   TEXT,                -- NULL on a tombstone row
    line_count UINTEGER,
    bytes      UBIGINT
);
CREATE TABLE hist.frontmatter (
    path TEXT, gen BIGINT, ord UBIGINT, key TEXT, value TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT, prop_rev TEXT
);
CREATE TABLE hist.section (
    path TEXT, gen BIGINT, node_seq UBIGINT, hpath TEXT, n UINTEGER, heading TEXT,
    level UTINYINT, node_rev TEXT, span_start UBIGINT, span_end UBIGINT
);
CREATE TABLE hist.link (
    src_path TEXT, gen BIGINT, seq UBIGINT, kind TEXT, target_raw TEXT,
    heading TEXT, block TEXT, alias TEXT,
    dest_path TEXT, dest_root TEXT, dest_root_path TEXT, exclusion TEXT,
    exclusion_path TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT, candidates TEXT[]
);
CREATE TABLE hist.frontmatter_link (
    src_path TEXT, gen BIGINT, seq UBIGINT, key TEXT, target_raw TEXT,
    dest_path TEXT, candidates TEXT[]
);
CREATE TABLE hist.lock (
    src_path TEXT, gen BIGINT, seq UBIGINT, object TEXT, dest_path TEXT,
    arm TEXT, selector TEXT, hpath TEXT, fingerprint TEXT, hash TEXT
);
CREATE TABLE hist.tag (
    path TEXT, gen BIGINT, seq UBIGINT, tag TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT
);
CREATE TABLE hist.frontmatter_tag (
    path TEXT, gen BIGINT, seq UBIGINT, tag TEXT, key TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT
);
CREATE TABLE hist.frontmatter_fault (
    path TEXT, gen BIGINT, line UBIGINT, error TEXT
);
CREATE TABLE hist.task (
    path TEXT, gen BIGINT, seq UBIGINT, checked BOOLEAN, depth UINTEGER,
    section_seq UBIGINT, hpath TEXT, text TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT
);
CREATE TABLE hist.base (
    path TEXT, gen BIGINT, tombstone BOOLEAN DEFAULT false,
    file_rev TEXT, bytes UBIGINT, error TEXT,
    filters TEXT, properties TEXT, extra TEXT
);
CREATE TABLE hist.base_view (
    path TEXT, gen BIGINT, ord UBIGINT, name TEXT, type TEXT,
    filters TEXT, config TEXT
);
CREATE TABLE hist.base_formula (
    path TEXT, gen BIGINT, ord UBIGINT, name TEXT, expr TEXT
);
-- The body split (docs/body-projection.md §4): narrow per-gen rows reference
-- content-addressed text, so an edit re-stores only chunks whose bytes are
-- new to this file's history.
CREATE TABLE hist.body (
    path TEXT, gen BIGINT, seq UBIGINT, section_seq UBIGINT, hpath TEXT,
    span_start UBIGINT, span_end UBIGINT, node_rev TEXT, body_key TEXT
);
CREATE TABLE hist.body_text (
    body_key TEXT,   -- full 64-hex blake3 of the chunk bytes (spec §4: corpus-wide address, full width)
    text     TEXT
);
CREATE TABLE hist.body_text_rg (
    gen           BIGINT  NOT NULL,
    max_rg_bytes  UBIGINT NOT NULL,
    tail_rows     UBIGINT NOT NULL,
    tail_rg_bytes UBIGINT NOT NULL
);
CREATE TABLE hist.pin (
    gen BIGINT, fingerprint VARCHAR, applied_at TIMESTAMP,
    files_added BIGINT, files_changed BIGINT, files_removed BIGINT,
    engine_version VARCHAR, cache_schema_version BIGINT,
    -- The SECOND witness beside the fingerprint (`base-projection.md` §7):
    -- base motion appends even when the fingerprint did not move, so the pin
    -- ledger carries what the append covered on BOTH planes. NULL = the
    -- append was handed no base walk.
    base_fold VARCHAR
);
CREATE TABLE IF NOT EXISTS hist.pin_meta (
    gen BIGINT PRIMARY KEY,
    sampled_utc_ms BIGINT NOT NULL
);
";

/// Append-only superseded ledgers shared verbatim between fresh v18 creation
/// and one-way in-place v17 → v18 upgrade.
const CACHE_SUPERSEDED_TABLES_SQL: &str = r"
CREATE TABLE IF NOT EXISTS hist.doc_superseded (
    path          TEXT NOT NULL,
    gen           BIGINT NOT NULL,
    superseded_at BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS hist.base_superseded (
    path          TEXT NOT NULL,
    gen           BIGINT NOT NULL,
    superseded_at BIGINT NOT NULL
);
";

/// Latest-generation views shared verbatim between fresh schema initialization
/// and one-way in-place v17 → v18 upgrade of existing v17 cache files.
///
/// Every child row `(path, gen)` belongs to a live `hist.doc` / `hist.base`
/// generation (tombstone generations write no child rows), so `ANTI JOIN`
/// against `hist.doc_superseded` / `hist.base_superseded` excludes superseded
/// and tombstoned generations directly without scanning `hist.doc` or running
/// a window sort.
const CACHE_LATEST_VIEWS_SQL: &str = r"
CREATE OR REPLACE VIEW hist.doc_latest AS
    SELECT d.* FROM hist.doc d
    ANTI JOIN hist.doc_superseded s ON d.path = s.path AND d.gen = s.gen;

CREATE OR REPLACE VIEW main.doc AS
    SELECT path, file_rev, line_count, bytes
    FROM hist.doc_latest WHERE NOT tombstone;
CREATE OR REPLACE VIEW main.frontmatter AS
    SELECT f.path, f.ord, f.key, f.value, f.span_start, f.span_end, f.node_rev,
           f.prop_rev
    FROM hist.frontmatter f
    ANTI JOIN hist.doc_superseded s ON f.path = s.path AND f.gen = s.gen;
CREATE OR REPLACE VIEW main.section AS
    SELECT s.path, s.node_seq, s.hpath, s.n, s.heading, s.level, s.node_rev,
           s.span_start, s.span_end
    FROM hist.section s
    ANTI JOIN hist.doc_superseded d ON s.path = d.path AND s.gen = d.gen;
CREATE OR REPLACE VIEW main.link AS
    SELECT l.src_path, l.seq, l.kind, l.target_raw, l.heading, l.block,
           l.alias, l.dest_path, l.dest_root, l.dest_root_path, l.exclusion,
           l.exclusion_path,
           (l.dest_path IS NOT NULL OR l.dest_root IS NOT NULL) AS resolved,
           l.span_start, l.span_end, l.node_rev, l.candidates
    FROM hist.link l
    ANTI JOIN hist.doc_superseded d ON l.src_path = d.path AND l.gen = d.gen;
CREATE OR REPLACE VIEW main.frontmatter_link AS
    SELECT f.src_path, f.seq, f.key, f.target_raw, f.dest_path, f.candidates
    FROM hist.frontmatter_link f
    ANTI JOIN hist.doc_superseded d ON f.src_path = d.path AND f.gen = d.gen;
CREATE OR REPLACE VIEW main.lock AS
    SELECT l.src_path, l.seq, l.object, l.dest_path, l.arm, l.selector, l.hpath,
           l.fingerprint, l.hash
    FROM hist.lock l
    ANTI JOIN hist.doc_superseded d ON l.src_path = d.path AND l.gen = d.gen;
CREATE OR REPLACE VIEW main.tag AS
    SELECT t.path, t.seq, t.tag, t.span_start, t.span_end, t.node_rev
    FROM hist.tag t
    ANTI JOIN hist.doc_superseded d ON t.path = d.path AND t.gen = d.gen;
CREATE OR REPLACE VIEW main.frontmatter_tag AS
    SELECT f.path, f.seq, f.tag, f.key, f.span_start, f.span_end, f.node_rev
    FROM hist.frontmatter_tag f
    ANTI JOIN hist.doc_superseded d ON f.path = d.path AND f.gen = d.gen;
CREATE OR REPLACE VIEW main.frontmatter_fault AS
    SELECT f.path, f.line, f.error
    FROM hist.frontmatter_fault f
    ANTI JOIN hist.doc_superseded d ON f.path = d.path AND f.gen = d.gen;
CREATE OR REPLACE VIEW main.task AS
    SELECT t.path, t.seq, t.checked, t.depth, t.section_seq, t.hpath, t.text,
           t.span_start, t.span_end, t.node_rev
    FROM hist.task t
    ANTI JOIN hist.doc_superseded d ON t.path = d.path AND t.gen = d.gen;
CREATE OR REPLACE VIEW main.body AS
    SELECT b.path, b.seq, b.section_seq, b.hpath, t.text,
           b.span_start, b.span_end, b.node_rev
    FROM hist.body b
    ANTI JOIN hist.doc_superseded d ON b.path = d.path AND b.gen = d.gen
    JOIN hist.body_text t USING (body_key);

CREATE OR REPLACE VIEW hist.base_latest AS
    SELECT b.* FROM hist.base b
    ANTI JOIN hist.base_superseded s ON b.path = s.path AND b.gen = s.gen;
CREATE OR REPLACE VIEW main.base AS
    SELECT path, file_rev, bytes, error, filters, properties, extra
    FROM hist.base_latest WHERE NOT tombstone;
CREATE OR REPLACE VIEW main.base_view AS
    SELECT v.path, v.ord, v.name, v.type, v.filters, v.config
    FROM hist.base_view v
    ANTI JOIN hist.base_superseded b ON v.path = b.path AND v.gen = b.gen;
CREATE OR REPLACE VIEW main.base_formula AS
    SELECT f.path, f.ord, f.name, f.expr
    FROM hist.base_formula f
    ANTI JOIN hist.base_superseded b ON f.path = b.path AND f.gen = b.gen;
";

/// Convenience views over `main.*` and the `_meridian_view` stamp, shared
/// between fresh v18 creation and one-way in-place v17 → v18 upgrade.
const CACHE_CONVENIENCE_VIEWS_SQL: &str = r"
CREATE OR REPLACE VIEW main.backlink AS
    SELECT dest_path AS path, src_path, kind, alias, NULL::TEXT AS key FROM main.link
    WHERE dest_path IS NOT NULL
    UNION ALL
    SELECT dest_path AS path, src_path, 'frontmatter' AS kind, NULL::TEXT AS alias, key
    FROM main.frontmatter_link WHERE dest_path IS NOT NULL;
CREATE OR REPLACE VIEW main.dangling AS
    SELECT src_path, target_raw FROM main.link
    WHERE kind IN ('wikilink','embed') AND dest_path IS NULL AND dest_root IS NULL
      AND exclusion IS NULL;
CREATE OR REPLACE VIEW main.record AS
    SELECT d.path, fm.type, fm.status, fm.owner, fm.session
    FROM main.doc d
    LEFT JOIN (
        SELECT path,
            max(value) FILTER (key = 'type')    AS type,
            max(value) FILTER (key = 'status')  AS status,
            max(value) FILTER (key = 'owner')   AS owner,
            max(value) FILTER (key = 'session') AS session
        FROM main.frontmatter
        WHERE key IN ('type', 'status', 'owner', 'session')
        GROUP BY path
    ) fm USING (path);
CREATE OR REPLACE VIEW main.tag_all AS
    SELECT path, tag, 'inline'      AS source, span_start, span_end, node_rev FROM main.tag
    UNION ALL
    SELECT path, tag, 'frontmatter' AS source, span_start, span_end, node_rev FROM main.frontmatter_tag;

-- The stamp is a view over the pin ledger: the highest committed (gen > 0) pin row IS the pin.
CREATE OR REPLACE VIEW main._meridian_view AS
    SELECT fingerprint AS as_of_fingerprint, gen, applied_at, cache_schema_version,
           base_fold
    FROM hist.pin
    WHERE gen > 0
    QUALIFY row_number() OVER (ORDER BY gen DESC) = 1;
";

const CREATE_BODY_TEXT_RG_SQL: &str = "\
CREATE TABLE IF NOT EXISTS hist.body_text_rg (\
    gen BIGINT NOT NULL, \
    max_rg_bytes UBIGINT NOT NULL, \
    tail_rows UBIGINT NOT NULL, \
    tail_rg_bytes UBIGINT NOT NULL\
)";

fn write_body_text_rg(
    conn: &Connection,
    generation: i64,
    rg: BodyTextRg,
) -> Result<(), duckdb::Error> {
    conn.execute_batch(CREATE_BODY_TEXT_RG_SQL)?;
    conn.execute("DELETE FROM hist.body_text_rg", [])?;
    conn.execute(
        "INSERT INTO hist.body_text_rg (gen, max_rg_bytes, tail_rows, tail_rg_bytes) \
         VALUES (?, ?, ?, ?)",
        duckdb::params_from_iter(
            [
                Value::BigInt(generation),
                Value::UBigInt(rg.max_rg_bytes),
                Value::UBigInt(rg.tail_rows),
                Value::UBigInt(rg.tail_rg_bytes),
            ]
            .iter(),
        ),
    )?;
    Ok(())
}

fn is_missing_body_text_rg_table(err: &duckdb::Error) -> bool {
    let msg = err.to_string();
    msg.contains("body_text_rg") && msg.contains("does not exist")
}

fn body_tables_present(conn: &Connection) -> Result<bool, ViewError> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_tables() \
         WHERE schema_name = 'hist' AND table_name IN ('body', 'body_text')",
        [],
        |row| row.get(0),
    )?;
    Ok(count == 2)
}

fn read_cached_body_text_rg(
    conn: &Connection,
    expected_gen: i64,
) -> Result<Option<BodyTextRg>, ViewError> {
    #[cfg(test)]
    if INJECT_PROBE_ERROR.with(|slot| slot.get().is_some()) {
        return Ok(None);
    }
    let mut stmt = match conn
        .prepare("SELECT gen, max_rg_bytes, tail_rows, tail_rg_bytes FROM hist.body_text_rg")
    {
        Ok(stmt) => stmt,
        Err(ref err) if is_missing_body_text_rg_table(err) => return Ok(None),
        Err(err) => return Err(ViewError::Duckdb(err)),
    };
    let mut rows = stmt.query([])?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let generation: i64 = first.get(0)?;
    let rg = BodyTextRg {
        max_rg_bytes: first.get(1)?,
        tail_rows: first.get(2)?,
        tail_rg_bytes: first.get(3)?,
    };
    if rows.next()?.is_some() || generation != expected_gen || rg.max_rg_bytes == u64::MAX {
        return Ok(None);
    }
    Ok(Some(rg))
}

fn init_cache_schema(conn: &Connection) -> Result<(), duckdb::Error> {
    conn.execute_batch("BEGIN")?;
    let res = (|| -> Result<(), duckdb::Error> {
        conn.execute_batch(CACHE_TABLES_SQL)?;
        conn.execute_batch(CACHE_SUPERSEDED_TABLES_SQL)?;
        conn.execute_batch(CACHE_LATEST_VIEWS_SQL)?;
        conn.execute_batch(CACHE_CONVENIENCE_VIEWS_SQL)?;
        // Stamp an atomic gen-0 schema sentinel row so even an empty-but-initialized
        // v18 file in the shared s17 drawer exposes cache_schema_version = 18 to
        // pre-v18 binaries (which recreate on mismatch instead of silently corrupting
        // ANTI JOIN views). Removed atomically when gen 1 commits.
        conn.execute(
            "INSERT INTO hist.pin \
             (gen, fingerprint, applied_at, files_added, files_changed, files_removed, \
              engine_version, cache_schema_version, base_fold) \
             VALUES (0, '', now(), 0, 0, 0, ?, ?, NULL)",
            duckdb::params![env!("CARGO_PKG_VERSION"), CACHE_SCHEMA_VERSION],
        )?;
        write_body_text_rg(conn, 0, BodyTextRg::default())?;
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

enum OpenSchema {
    Current(Pin),
    MigrateV17(Pin),
    Recreate,
}

/// Atomically upgrade an existing v17 cache file in place to v18: recreate and
/// backfill `hist.doc_superseded` / `hist.base_superseded`, replace all latest
/// and convenience views (including key-pruned `main.record` and `gen > 0`
/// `_meridian_view`), and append one zero-delta v18 pin row preserving
/// `pin.fingerprint` and `pin.base_fold` so pre-v18 binaries refuse the file
/// instead of silently corrupting `ANTI JOIN` views.
fn migrate_v17_to_v18(
    conn: &Connection,
    pin: &Pin,
    body_text_rg: Option<BodyTextRg>,
) -> Result<(), ViewError> {
    conn.execute_batch("BEGIN")?;
    let res = (|| -> Result<(), ViewError> {
        conn.execute_batch(
            "DROP TABLE IF EXISTS hist.doc_superseded; \
             DROP TABLE IF EXISTS hist.base_superseded;",
        )?;
        conn.execute_batch(CACHE_SUPERSEDED_TABLES_SQL)?;
        // `lead(gen)` ordered by `gen ASC` with `next_gen > gen` already emits
        // each superseded `(path, gen, next_gen)` at most once even if duplicate
        // `(path, gen)` rows exist (earlier duplicates see `next_gen == gen`),
        // avoiding a redundant HashAggregate over `hist.doc` / `hist.base`.
        conn.execute_batch(
            "INSERT INTO hist.doc_superseded (path, gen, superseded_at) \
                 SELECT path, gen, next_gen \
                 FROM ( \
                     SELECT path, gen, \
                            lead(gen) OVER (PARTITION BY path ORDER BY gen ASC) AS next_gen \
                     FROM hist.doc \
                 ) \
                 WHERE next_gen IS NOT NULL AND next_gen > gen; \
             INSERT INTO hist.base_superseded (path, gen, superseded_at) \
                 SELECT path, gen, next_gen \
                 FROM ( \
                     SELECT path, gen, \
                            lead(gen) OVER (PARTITION BY path ORDER BY gen ASC) AS next_gen \
                     FROM hist.base \
                 ) \
                 WHERE next_gen IS NOT NULL AND next_gen > gen;",
        )?;
        conn.execute_batch(CACHE_LATEST_VIEWS_SQL)?;
        conn.execute_batch(CACHE_CONVENIENCE_VIEWS_SQL)?;
        conn.execute(
            "INSERT INTO hist.pin \
             (gen, fingerprint, applied_at, files_added, files_changed, files_removed, \
              engine_version, cache_schema_version, base_fold) \
             VALUES (?, ?, now(), 0, 0, 0, ?, ?, ?)",
            duckdb::params_from_iter(
                [
                    Value::BigInt(pin.generation + 1),
                    Value::Text(pin.fingerprint.clone()),
                    Value::Text(env!("CARGO_PKG_VERSION").to_owned()),
                    Value::BigInt(CACHE_SCHEMA_VERSION),
                    pin.base_fold
                        .as_deref()
                        .map_or(Value::Null, |f| Value::Text(f.to_owned())),
                ]
                .iter(),
            ),
        )?;
        if let Some(rg) = body_text_rg {
            write_body_text_rg(conn, pin.generation + 1, rg)?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

impl SqlStore {
    /// Best-effort clustering of `hist.frontmatter` by `(key, path, ord)` in its
    /// own transaction so `DuckDB` row-group zonemaps prune key-filtered queries.
    /// Skips tables that fit in a single physical row group (`<= SQL_ROW_GROUP_SIZE`
    /// rows, where zonemaps cannot prune keys) and skips whenever an active read
    /// holds the instance (`Arc::strong_count(&self.policy) != 1`), pausing new
    /// snapshot reads for the duration so `CHECKPOINT` / DDL never collide with a
    /// concurrent `snapshot: true` reader.
    ///
    /// Never calls `recover_retired()` in place: if any `CHECKPOINT`, `COMMIT`,
    /// `ROLLBACK`, or DDL failure can invalidate the `ATTACH`ed catalog, this
    /// method calls `retire_invalidated` and returns the underlying
    /// `Err(ViewError::Duckdb(err))` so `sync_catalog_at` and
    /// `SqlEscalation::run_capped` observe the real error (preserving
    /// `is_memory_limit()` for escalation + recovery) instead of converting an
    /// OOM retirement into non-escalatable `ViewError::Busy`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn try_cluster_frontmatter_best_effort(&mut self) -> Result<(), ViewError> {
        let _pause = self.pause_snapshot_reader();
        if Arc::strong_count(&self.policy) != 1 {
            return Ok(());
        }
        self.policy.check()?;
        let _file_op = self.begin_file_op("sql cache frontmatter cluster")?;
        let multi_rg_sql = format!(
            "SELECT EXISTS(SELECT 1 FROM hist.frontmatter LIMIT 1 OFFSET {SQL_ROW_GROUP_SIZE})"
        );
        let spans_multiple_rgs = match self
            .conn
            .query_row(&multi_rg_sql, [], |r| r.get::<_, bool>(0))
        {
            Ok(b) => b,
            Err(err) => {
                timing::say!(
                    "sql-cache: {} frontmatter clustering skipped (probe: {err})",
                    self.file.display(),
                );
                if is_invalidated_error(&err) {
                    self.retire_invalidated("sql cache invalidated during frontmatter probe");
                    return Err(ViewError::Duckdb(err));
                }
                return Ok(());
            }
        };
        if !spans_multiple_rgs {
            return Ok(());
        }
        self.verify_file_op_still_valid("sql cache frontmatter cluster")?;
        self.policy.check()?;
        if let Err(err) = self.conn.execute_batch("CHECKPOINT") {
            timing::say!(
                "sql-cache: {} frontmatter clustering skipped (pre-sort CHECKPOINT: {err})",
                self.file.display(),
            );
            if !is_active_txn_checkpoint_error(&err) {
                self.retire_invalidated("sql cache frontmatter pre-sort checkpoint failed");
                return Err(ViewError::Duckdb(err));
            }
            return Ok(());
        }
        self.uncheckpointed = wal_nonempty(&self.file);
        if let Err(err) = self.conn.execute_batch("BEGIN") {
            timing::say!(
                "sql-cache: {} frontmatter clustering skipped (BEGIN: {err})",
                self.file.display(),
            );
            if is_invalidated_error(&err) {
                self.retire_invalidated("sql cache invalidated during frontmatter begin");
                return Err(ViewError::Duckdb(err));
            }
            return Ok(());
        }
        let res = self.conn.execute_batch(
            "CREATE TABLE hist._frontmatter_sorted AS \
                 SELECT * FROM hist.frontmatter ORDER BY key, path, ord; \
             DROP TABLE hist.frontmatter; \
             ALTER TABLE hist._frontmatter_sorted RENAME TO frontmatter;",
        );
        match res {
            Ok(()) => {
                if let Err(err) = self
                    .verify_file_op_still_valid("sql cache frontmatter cluster")
                    .and_then(|()| self.policy.check())
                {
                    self.rollback_or_retire("sql cache frontmatter cluster rollback failed");
                    return Err(err);
                }
                self.uncheckpointed = true;
                if let Err(err) = self.conn.execute_batch("COMMIT") {
                    self.rollback_or_retire("sql cache frontmatter cluster rollback failed");
                    timing::say!(
                        "sql-cache: {} frontmatter clustering rolled back (COMMIT: {err})",
                        self.file.display(),
                    );
                    self.retire_invalidated("sql cache frontmatter cluster commit failed");
                    return Err(ViewError::Duckdb(err));
                }
                self.verify_file_op_still_valid("sql cache frontmatter cluster")?;
                self.policy.check()?;
                if let Err(err) = self.conn.execute_batch("CHECKPOINT") {
                    timing::say!(
                        "sql-cache: {} post-cluster CHECKPOINT failed ({err})",
                        self.file.display(),
                    );
                    if !is_active_txn_checkpoint_error(&err) {
                        self.retire_invalidated(
                            "sql cache frontmatter post-cluster checkpoint failed",
                        );
                        return Err(ViewError::Duckdb(err));
                    }
                    return Ok(());
                }
                self.uncheckpointed = wal_nonempty(&self.file);
                Ok(())
            }
            Err(err) => {
                self.rollback_or_retire("sql cache frontmatter cluster rollback failed");
                timing::say!(
                    "sql-cache: {} frontmatter clustering skipped ({err}); keeping unclustered layout",
                    self.file.display(),
                );
                if is_invalidated_error(&err) || self.is_retired() {
                    self.retire_invalidated("sql cache invalidated during frontmatter clustering");
                    return Err(ViewError::Duckdb(err));
                }
                Ok(())
            }
        }
    }
}

/// The file's current committed pin — the highest-generation (`gen > 0`) `hist.pin` row.
#[derive(Debug, Clone)]
pub struct Pin {
    /// The append counter the pin row rode in on.
    pub generation: i64,
    /// The corpus fingerprint the file is at.
    pub fingerprint: String,
    /// The payload schema version the file was written under.
    pub cache_schema_version: i64,
    /// The `.base` witness the same append covered (`base-projection.md` §7);
    /// `None` = that append was handed no base walk.
    pub base_fold: Option<String>,
}

/// What one [`SqlStore::sync`] append did (the pin-ledger counts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendCounts {
    /// The generation the append wrote.
    pub generation: i64,
    /// Paths new to the corpus.
    pub added: u64,
    /// Paths re-projected: content moved, or link resolution moved under them.
    pub changed: u64,
    /// Paths tombstoned.
    pub removed: u64,
}

/// One sync's `.base` plane delta (`base-projection.md` §7).
///
/// Default is the NOT-ASKED delta: no walk was handed in, so nothing
/// re-projects and nothing is tombstoned. It is deliberately indistinguishable
/// from a walk that found every member unmoved, because in both cases the base
/// rows the file already holds stay exactly as they are.
#[derive(Default)]
struct BaseDelta {
    /// Indices into the caller's walk, paired with each member's computed
    /// `file_rev` (`None` when unreadable). Keeps member bytes borrowed instead
    /// of copying them into a second corpus-sized delta before batching begins.
    reproject: Vec<(usize, Option<String>)>,
    /// Member paths to tombstone.
    removed: Vec<String>,
    /// Every moved member's path — the affected-set key source.
    moved_keys: BTreeSet<String>,
}

/// The `text` cell of a staged or loaded `body` row
/// (`path, seq, section_seq, hpath, text, …`).
const BODY_COL_TEXT: usize = 4;

/// One append's already-decided inputs. The cache diff and corpus-wide name
/// index are fixed before any batch writes into the transaction.
#[derive(Clone, Copy)]
struct AppendPlan<'a> {
    docs: &'a dyn model::catalog::DocumentCatalog,
    reproject: &'a BTreeSet<String>,
    index: &'a model::CorpusIndex,
    corpus: &'a dyn model::catalog::NameCorpus,
    mounts: Option<&'a addr::MountSet>,
    exclusion: Option<ExclusionProbe<'a>>,
    base: Option<&'a BaseWalk<'a>>,
    base_delta: &'a BaseDelta,
    removed: &'a [String],
    counts: AppendCounts,
    fingerprint: &'a str,
    base_fold: Option<&'a str>,
    sampled_utc_ms: Option<i64>,
}

/// Membership is decided before BEGIN; a load fault never removes a row.
fn with_document<T>(
    docs: &dyn model::catalog::DocumentCatalog,
    path: &str,
    read: impl FnOnce(&model::Document) -> T,
) -> Result<T, ViewError> {
    let invalid = || {
        ViewError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("catalog member {path:?} is absent or has the wrong revision"),
        ))
    };
    let revision = docs.revision(path).ok_or_else(invalid)?;
    let lease = docs.pin(path).map_err(ViewError::Io)?.ok_or_else(invalid)?;
    let doc = lease.document().map_err(ViewError::Io)?;
    if doc.root.node_rev != *revision {
        return Err(invalid());
    }
    Ok(read(doc))
}

/// Estimated projected-row budget before exclusion payloads are added. The
/// threshold is checked after a whole document/member, which can overshoot it
/// and share a batch with earlier rows; no document is truncated.
const STAGED_BATCH_BYTES: usize = 32 * 1024 * 1024;

fn value_payload_bytes(value: &Value) -> usize {
    match value {
        Value::Text(text) | Value::Enum(text) => text.capacity(),
        Value::Blob(bytes) => bytes.capacity(),
        Value::List(items) | Value::Array(items) => items.iter().fold(
            items.capacity().saturating_mul(size_of::<Value>()),
            |n, item| n.saturating_add(value_payload_bytes(item)),
        ),
        Value::Struct(fields) => fields.iter().fold(0usize, |n, (key, value)| {
            n.saturating_add(key.capacity())
                .saturating_add(size_of::<String>())
                .saturating_add(value_payload_bytes(value))
        }),
        Value::Map(fields) => fields.iter().fold(0usize, |n, (key, value)| {
            n.saturating_add(size_of::<(Value, Value)>())
                .saturating_add(value_payload_bytes(key))
                .saturating_add(value_payload_bytes(value))
        }),
        Value::Union(member) => size_of::<Value>().saturating_add(value_payload_bytes(member)),
        _ => 0,
    }
}

/// Count only rows added since `seen`: each row is visited once for the whole
/// append, even as the current batch grows document by document. A `section`,
/// `task` or `body` row is counted with the address staging beside it
/// (`Rows::section_addr`, `Rows::task_section`, `Rows::body_section`).
fn newly_staged_bytes(rows: &Rows, seen: &mut [usize; 14]) -> usize {
    let tables = [
        &rows.doc,
        &rows.frontmatter,
        &rows.section,
        &rows.link,
        &rows.frontmatter_link,
        &rows.lock,
        &rows.tag,
        &rows.frontmatter_tag,
        &rows.frontmatter_fault,
        &rows.task,
        &rows.base,
        &rows.base_view,
        &rows.base_formula,
        &rows.body,
    ];
    let mut bytes = 0usize;
    for addr in &rows.section_addr[seen[2]..] {
        bytes = bytes
            .saturating_add(size_of::<crate::SectionAddr>())
            .saturating_add(addr.seg.capacity());
    }
    let governed = (rows.task.len() - seen[9]) + (rows.body.len() - seen[13]);
    bytes = bytes.saturating_add(governed.saturating_mul(size_of::<Option<usize>>()));
    for (i, table) in tables.iter().enumerate() {
        for row in &table[seen[i]..] {
            let row_bytes = size_of::<Vec<Value>>()
                .saturating_add(row.capacity().saturating_mul(size_of::<Value>()));
            bytes = bytes.saturating_add(row.iter().fold(row_bytes, |n, value| {
                n.saturating_add(value_payload_bytes(value))
            }));
        }
        seen[i] = table.len();
    }
    bytes
}

/// Every lane's spill budget (card sql-spill-config-lockout): the `DuckDB`
/// default is 90% of available disk — effectively unbounded, and it `ENOSPC`ed
/// a host (one query spilled >9 GiB into the seat's cwd).
const SPILL_BUDGET: &str = "8GiB";

/// Shut the query lane to COMMUNITY extension code (card
/// sql-extension-ddl-escapes-rollback-lane).
///
/// `BEGIN → statement → ROLLBACK` is a TRANSACTION, and a transaction covers
/// only what `DuckDB`'s own catalog and storage put inside it. An extension
/// loads onto the shared `DatabaseInstance`, not into the caller's
/// transaction, and is then free to write through its own path: measured
/// 2026-08-23, `LOAD duckpgq; …; CREATE PROPERTY GRAPH g …` left
/// `sql.main.__duckpgq_internal` holding 2 rows in the drawer AFTER the call,
/// and a second `CREATE PROPERTY GRAPH g` answered `Property graph table with
/// name g already exists`. The same call's `CREATE TABLE n`/`e` were gone —
/// core DDL rolls back exactly as the contract says. A bare `LOAD duckpgq`
/// with no DDL at all also survived the call, leaking the extension (parser
/// override included) onto every later caller of that root.
///
/// **The line is third-party code, and it is drawn where this codebase
/// already draws it.** The NO-SANDBOX posture accepts the caller's own
/// reach — `read_csv('/etc/hosts')` answers rows, not a refusal,
/// because every caller already holds a shell (`registry/tests/sql_op.rs`
/// `sql_lifecycle_over_the_wire`). That posture is about what a caller may do
/// TO ITSELF. It says nothing about unaudited third-party code writing the
/// DRAWER THAT EVERY OTHER CALLER SHARES, which is the defect here — and
/// which no caller's shell could do on the others' behalf. So the gate is
/// exactly one `SET`, and it is the narrowest one that closes the class:
///
/// - `duckpgq` is a **community** extension (`installed_from = community`);
///   `fts`, `vss`, `json`, `parquet`, `icu` are **core**. `LOAD fts` and
///   `LOAD vss` keep working, and both were measured transactional:
///   `PRAGMA create_fts_index` over a durable `hist` table left no
///   `fts_main_*` schema behind, and an HNSW index built under
///   `hnsw_enable_experimental_persistence` left neither index nor table.
/// - A community extension cannot slip in by the back door either: they do
///   not autoload (a bare `SELECT quack('hello')` answered `Did you mean
///   "quarter"?` with `quack` installed and both autoload settings on), and
///   `CREATE PROPERTY GRAPH` with no prior `LOAD` is a parser error.
/// - The `SET` is one-way **by code, not by observation**: at the vendored
///   v1.5.4, `AllowCommunityExtensionsSetting::Scope =
///   SettingScopeTarget::GLOBAL_ONLY` (`settings.hpp:144-153`, so it is
///   DBConfig-level and survives every `try_clone`), and its `OnSet` throws
///   `Cannot change allow_community_extensions setting while database is
///   running` for any `true` input once `info.db` is set
///   (`custom_settings.cpp:153-157`). Tightening at runtime is allowed;
///   loosening is not.
/// - **The gate's precondition holds by the same mechanism.** It bites inside
///   `extension_load.cpp:482-497`, which only runs while
///   `allow_unsigned_extensions` is false — and that setting is likewise
///   `GLOBAL_ONLY`, defaults false, and refuses a runtime `true`
///   (`settings.hpp:198-207`, `custom_settings.cpp:197-201`). We never set it,
///   so no caller can unlock the branch this gate lives in.
/// - The knob touches nothing else: its `OnSet` is those four lines. Contrast
///   `EnableExternalAccessSetting::OnSet` (`custom_settings.cpp:744-767`),
///   which whitelists the temp dir as it closes and therefore FREEZES
///   `temp_directory` — the ordering coupling an earlier draft of this gate
///   introduced, and which this one simply does not have.
///
/// This is a door, not a sandbox: one execution path for every caller, no
/// per-caller profile, external access untouched, and the configuration NOT
/// locked — a caller's `SET memory_limit` still succeeds.
///
/// **What it does not close**, named rather than implied: a core extension
/// that wrote outside the caller's transaction would still reach the drawer.
/// That would be a `DuckDB` bug in `DuckDB`'s own code, reportable upstream —
/// not unaudited third-party code the engine chose to run. A caller's global
/// `SET` was the other open leak here; it is closed by
/// [`restore_global_config`], not by this gate (card
/// `sql-set-config-cross-caller-starvation`, a ruling of its own).
///
/// **Every caller-SQL door takes it, with no exemptions** — [`SqlStore::open`]
/// and [`SqlStore::recreate`] (so `SqlStore::query`'s `try_clone` inherits it
/// by `GLOBAL_ONLY` scope), `mrd sql`'s `:memory:` lane, and
/// `registry::mw_sql`'s middleware projection. The last two have no drawer to
/// leak into; they are gated anyway, because a door that admits third-party
/// extension code while its siblings refuse it would make the DOOR, not the
/// statement, decide what the contract means.
///
/// # Errors
/// Propagates the `DuckDB` error from the `SET`.
pub fn apply_extension_gate(conn: &Connection) -> duckdb::Result<()> {
    conn.execute_batch("SET allow_community_extensions=false;")
}

/// Every GLOBAL-scope setting `DuckDB` reports, `(name, value)`, sorted by
/// name. LOCAL-scope settings are deliberately absent: they live on the
/// connection, and `SqlStore::query`'s clone dies at the end of the call, so
/// they cannot reach the next caller (measured on
/// `hnsw_enable_experimental_persistence`). A `NULL` value is skipped —
/// there is nothing to put back and `SET x=NULL` is not the way to say it.
fn global_config_snapshot(conn: &Connection) -> duckdb::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT name, value::VARCHAR FROM duckdb_settings() \
         WHERE scope::VARCHAR = 'GLOBAL' AND value IS NOT NULL ORDER BY name",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.collect()
}

/// How many restore passes [`restore_global_config`] runs before it reports
/// what it could not put back. Two, because `DuckDB` DERIVES some settings
/// from others: restoring `memory_limit` re-derives
/// `write_buffer_row_group_memory_limit`, which a single alphabetical pass
/// would then leave at the caller's value on a host where the derived name
/// sorts first.
const RESTORE_PASSES: usize = 2;

/// Put back every GLOBAL-scope setting a caller's statement moved, so the
/// caller's `SET` governs its own call and nothing after it (card
/// `sql-set-config-cross-caller-starvation`).
///
/// **Why this shape and not the other two.** The leak is real and it is the
/// ROOT's, not the caller's: the resident daemon holds one `DatabaseInstance`
/// per workspace for its whole life, `SqlStore::query`'s `try_clone` is a new
/// connection on that SAME instance, and a GLOBAL `SET` writes the `DBConfig`
/// they share — so `SET memory_limit='1MB'` starved every later caller of a
/// fleet-shared root until the daemon restarted. `BEGIN … ROLLBACK` cannot
/// reach it: that is a transaction, and engine config is not in one. The fix
/// took this shape over locking the configuration precisely because it takes
/// NOTHING away — the NO-SANDBOX posture answers "may a caller do X?", and
/// this defect asks "may a caller's X outlive its call and bind every OTHER
/// caller?".
///
/// **Snapshot-and-re-`SET`, never `RESET`.** `RESET temp_directory` would
/// restore `DuckDB`'s default, not [`apply_spill_containment`]'s value, and
/// silently unbound the spill that card `sql-spill-config-lockout` exists to
/// bound. The `before` snapshot is taken with the engine's own values already
/// in force, so putting it back is putting the ENGINE's value back. Measured
/// 2026-08-24: a caller `SET temp_directory='/tmp/mrd-hostile-probe'` came
/// back to the drawer-derived spill dir, and `max_temp_directory_size` to
/// `8.0 GiB`.
///
/// Returns the names it could NOT put back — empty on the ordinary path. Two
/// classes can appear there, both measured on `DuckDB` v1.5.4:
///
/// - A setting `DuckDB` refuses to re-`SET` to the value it just reported
///   (`force_variant_shredding` reads `INVALID`, which is not an accepted
///   input). Eight of the 134 GLOBAL settings are in this class; seven of
///   them also refuse a caller's `SET` ("Cannot change … while database is
///   running", "not adjustable by a user"), so they can never drift in the
///   first place.
/// - `lock_configuration`, which is one-way BY DESIGN. A call can contain
///   multiple statements, so the frozen values need not be the engine's.
///
/// The resident store must act on failures of its writer policy (flush count,
/// allocator maintenance and configuration lock), or an unreadable snapshot. Other settings remain
/// best effort: some reported sizes are rounded and do not round-trip exactly.
enum RestoreGlobalOutcome {
    Restored(Vec<String>),
    SnapshotOom,
}

fn restore_global_config_checked(
    conn: &Connection,
    before: &[(String, String)],
) -> RestoreGlobalOutcome {
    let mut drifted: Vec<(String, String)> = Vec::new();
    for pass in 0..=RESTORE_PASSES {
        let now = match global_config_snapshot(conn) {
            Ok(now) => now,
            Err(err) if is_memory_limit_error(&err) => {
                return RestoreGlobalOutcome::SnapshotOom;
            }
            Err(_) => {
                // The snapshot itself failed (a locked or dying instance): say so
                // by name rather than reporting a clean restore we never made.
                return RestoreGlobalOutcome::Restored(vec![
                    "<config snapshot unavailable>".to_owned(),
                ]);
            }
        };
        drifted = before
            .iter()
            .filter(|(name, was)| {
                now.iter()
                    .any(|(seen, is_now)| seen == name && is_now != was)
            })
            .cloned()
            .collect();
        // The last iteration only MEASURES: it reports what the passes before
        // it failed to put back.
        if drifted.is_empty() || pass == RESTORE_PASSES {
            break;
        }
        for (name, was) in &drifted {
            #[cfg(test)]
            if matches!(name.as_str(), "memory_limit" | "max_memory")
                && KEEP_MEMORY_LIMIT.with(std::cell::Cell::get)
            {
                continue;
            }
            let value = was.replace('\'', "''");
            // Best effort by construction — the names that refuse are this
            // function's return value, not its error.
            let _ = conn.execute_batch(&format!("SET \"{name}\"='{value}';"));
        }
    }
    RestoreGlobalOutcome::Restored(drifted.into_iter().map(|(name, _)| name).collect())
}

pub fn restore_global_config(conn: &Connection, before: &[(String, String)]) -> Vec<String> {
    match restore_global_config_checked(conn, before) {
        RestoreGlobalOutcome::Restored(unrestored) => unrestored,
        RestoreGlobalOutcome::SnapshotOom => vec!["<config snapshot unavailable>".to_owned()],
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only: [`restore_global_config`] on this thread leaves the limit
    /// (`memory_limit` and its alias `max_memory`) as it is, as `DuckDB` does
    /// when running reads hold the memory a lower limit would need, and
    /// reports it unrestored.
    static KEEP_MEMORY_LIMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Bound the connection's disk spill (card sql-spill-config-lockout):
/// `spill_dir` becomes the ABSOLUTE `temp_directory`, with [`SPILL_BUDGET`]
/// as `max_temp_directory_size`. Plain config, never a sandbox (the
/// NO-SANDBOX ruling, 2026-08-14) — nothing is locked, and a caller's own
/// `SET` can re-point it FOR THE LENGTH OF THAT CALL
/// ([`restore_global_config`] puts the engine's value back at the end of it,
/// card `sql-set-config-cross-caller-starvation`; the `SET` still succeeds,
/// which is what the NO-SANDBOX ruling asserts). The `DuckDB` defaults were
/// the defect this repairs:
/// a `.tmp` path RELATIVE to the shell cwd (no flag changes the process cwd,
/// so spills landed wherever the seat happened to be) and a %-of-disk budget.
///
/// # Errors
/// Propagates the `DuckDB` error from the two `SET`s.
pub fn apply_spill_containment(conn: &Connection, spill_dir: &Path) -> duckdb::Result<()> {
    // Best-effort: DuckDB creates the directory on first spill too.
    let _ = std::fs::create_dir_all(spill_dir);
    let spill = spill_dir.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "SET temp_directory='{spill}';\n\
         SET max_temp_directory_size='{SPILL_BUDGET}';"
    ))
}

/// One result column of a served query.
#[derive(Debug)]
pub struct ColMeta {
    /// The column name as `DuckDB` reports it.
    pub name: String,
    /// A friendly type name (best effort, from the arrow schema).
    pub ty: String,
}

/// Short deterministic hash of a SQL statement for engine logs (slow-op lines
/// and retired-instance read attribution). Avoids logging raw query text while
/// correlating a slow op with an outstanding read.
#[must_use]
pub fn query_hash(sql: &str) -> String {
    let hex = blake3::hash(sql.as_bytes()).to_hex();
    hex[..12].to_owned()
}

/// How often [`SqlRead::run_until`] asks whether its caller has left or its
/// instance has retired, and, once either is true, how often it re-sends the
/// interrupt. Re-sent because `DuckDB` clears a connection's interrupt flag
/// each time a statement starts, so one signal can land in the gap before a
/// statement (or the next statement of a multi-statement call) and be
/// discarded.
pub const LEAVE_TICK: Duration = Duration::from_millis(50);

/// How many rows [`run_query_checked`] materializes between stop checks so a
/// query whose rows are already buffered in `DuckDB` still aborts promptly
/// when the caller leaves or the instance retires.
const ROW_STOP_CHECK_STRIDE: usize = 256;

/// [`run_query_checked`] beside a watcher that interrupts `conn` while `stop`
/// answers `true`. The watcher is joined before this returns, so no
/// interrupt reaches the `ROLLBACK` and config restore that follow; a flag
/// it left set is cleared when the `ROLLBACK` starts.
fn run_query_until(
    conn: &Connection,
    query: &str,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<ColMeta>, Vec<Vec<Json>>), String> {
    let interrupt = conn.interrupt_handle();
    watched(stop, &|| interrupt.interrupt(), || {
        run_query_checked(conn, query, stop)
    })
}

/// Run `body` beside a watcher thread that calls `interrupt` every
/// [`LEAVE_TICK`] while `gone` answers `true`, and end the watcher when
/// `body` ends — by returning or by unwinding. A body that panics would
/// otherwise leave the watcher looping and `thread::scope` waiting on it for
/// ever, holding the request thread and everything it owns.
///
/// A watcher thread the host cannot spawn leaves `body` unwatched — the
/// behaviour before the watcher existed — rather than failing a call that
/// can still be answered.
fn watched<T>(
    gone: &(dyn Fn() -> bool + Sync),
    interrupt: &(dyn Fn() + Sync),
    body: impl FnOnce() -> T,
) -> T {
    /// Ends the watcher on drop, so every exit from `body` ends it.
    struct EndWatch<'a> {
        done: &'a AtomicBool,
        watcher: Option<std::thread::Thread>,
    }
    impl Drop for EndWatch<'_> {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            // Woken, so a call that finished never waits out the tick.
            if let Some(watcher) = &self.watcher {
                watcher.unpark();
            }
        }
    }

    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new()
            .name("sql-leave-watch".into())
            .spawn_scoped(scope, || {
                while !done.load(Ordering::Acquire) {
                    if gone() {
                        interrupt();
                    }
                    std::thread::park_timeout(LEAVE_TICK);
                }
            })
            .ok();
        let _end = EndWatch {
            done: &done,
            watcher: watcher.map(|w| w.thread().clone()),
        };
        body()
    })
}

/// Execute one caller query on `conn` and materialise all rows + column
/// metadata. Returns the SQL error string (never a structured error) so the
/// caller can buffer it into its answer — the engine's words flow verbatim.
///
/// # Errors
/// The error is the `DuckDB` message, extended with the OQ1 teaching when the
/// statement was DML against a latest view (`Binder Error: Can only update
/// base table` — the remedy names the hist lane), and with the column lists
/// of the face relations involved when it names a column that does not exist
/// ([`column_lists`]).
pub fn run_query(conn: &Connection, query: &str) -> Result<(Vec<ColMeta>, Vec<Vec<Json>>), String> {
    run_query_checked(conn, query, &|| false)
}

fn run_query_checked(
    conn: &Connection,
    query: &str,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<ColMeta>, Vec<Vec<Json>>), String> {
    if stop() {
        return Err("Interrupt Error: Interrupted!".to_owned());
    }
    // Read before the statement: a failed prepare leaves `conn`'s transaction
    // aborted, and it answers nothing more.
    let catalog: Option<String> = conn
        .query_row("SELECT current_database()", [], |row| row.get(0))
        .ok();
    let refuse = |e: duckdb::Error| {
        let error = e.to_string();
        let lists = column_lists(conn, catalog.as_deref(), query, &error);
        format!("{}{lists}", teach(&error))
    };
    let mut stmt = conn.prepare(query).map_err(refuse)?;
    if stop() {
        return Err("Interrupt Error: Interrupted!".to_owned());
    }
    let mut rows = stmt.query([]).map_err(refuse)?;

    // Column metadata is available once the query has executed (`query` binds +
    // executes); collect owned copies before stepping the rows. The tz flags
    // ride beside the names: `ValueRef` drops the arrow timestamp's timezone,
    // and a tz-aware column renders with the `+00` marker (§ S1).
    let (columns, tz_cols): (Vec<ColMeta>, Vec<bool>) = {
        let stmt_ref = rows
            .as_ref()
            .ok_or_else(|| "no result statement".to_owned())?;
        let n = stmt_ref.column_count();
        let mut cols = Vec::with_capacity(n);
        let mut tz = Vec::with_capacity(n);
        for i in 0..n {
            let name = stmt_ref
                .column_name(i)
                .map_or_else(|_| format!("col{i}"), String::clone);
            let dt = stmt_ref.column_type(i);
            tz.push(matches!(
                dt,
                duckdb::arrow::datatypes::DataType::Timestamp(_, Some(_))
            ));
            cols.push(ColMeta {
                name,
                ty: arrow_type_name(&dt),
            });
        }
        (cols, tz)
    };

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if out.len().is_multiple_of(ROW_STOP_CHECK_STRIDE) && stop() {
            return Err("Interrupt Error: Interrupted!".to_owned());
        }
        let mut r = Vec::with_capacity(tz_cols.len());
        for (i, tz_col) in tz_cols.iter().enumerate() {
            let v = row
                .get_ref(i)
                .map_or(Json::Null, |v| value_ref_to_json(v, *tz_col));
            r.push(v);
        }
        out.push(r);
    }
    Ok((columns, out))
}

/// Face names that were retired by a rename, and the name that replaced each.
/// The renames shipped with no compat alias, so the catalog refusal IS the
/// whole migration path — a caller who learned the old face last week must
/// read the new word out of the error itself.
const RETIRED_NAMES: &[(&str, &str)] = &[("card", "record")];

/// `DuckDB`'s built-in metadata surfaces. Its Did-you-mean is pure edit
/// distance over the WHOLE catalog, so a retired face name can fit one of
/// these by accident (`card` → `pg_attrdef`, `board_drift` →
/// `duckdb_constraints`). None of them is ever the answer to a face question.
const CATALOG_INTERNAL_PREFIXES: &[&str] = &["pg_", "duckdb_", "sqlite_"];

/// Whether a Did-you-mean line offers a catalog internal as the fit.
fn suggests_catalog_internal(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix("Did you mean \"") else {
        return false;
    };
    CATALOG_INTERNAL_PREFIXES
        .iter()
        .any(|p| rest.starts_with(p))
}

/// The unknown table name out of `DuckDB`'s catalog refusal, e.g.
/// `Catalog Error: Table with name card does not exist!` → `card`.
fn unknown_table(error: &str) -> Option<&str> {
    let rest = error.split_once("Table with name ")?.1;
    rest.split_once(" does not exist").map(|(name, _)| name)
}

/// Extend a view-DML refusal with its remedy (ruling OQ1: the refusal
/// teaches). `DuckDB`'s words stay verbatim and first; the teaching follows.
///
/// Two more arms ride the same register — reason first, then a suggestion
/// that fits: a retired face name names its replacement
/// ([`RETIRED_NAMES`]), and a Did-you-mean fitted to a catalog internal is
/// dropped ([`CATALOG_INTERNAL_PREFIXES`]). Near-miss face suggestions
/// (`records` → `record`) are untouched.
fn teach(error: &str) -> String {
    // DuckDB's three view-DML spellings: UPDATE/DELETE answer a Binder
    // Error naming base tables; INSERT answers a Catalog Error ("doc is not
    // an table" — a name that exists but is not a base table).
    if error.contains("Can only update base table")
        || error.contains("Can only delete from base table")
        || error.contains("is not an table")
        || error.contains("is not a table")
    {
        return format!(
            "{error}\nThe latest layer is views over append-only history; \
             ephemeral DML is accepted against the hist tables instead \
             (e.g. UPDATE hist.doc ...) — visible to your own statement, \
             rolled back at call end, never durable."
        );
    }

    // The extension gate's own refusal (card
    // sql-extension-ddl-escapes-rollback-lane). DuckDB blames the WRONG
    // setting here — it reports the signature check and names
    // `allow_unsigned_extensions`, because a community extension is unsigned
    // by construction — so the caller is left hunting a knob that is not the
    // one that stopped it. Say which gate it hit, and why.
    if error.contains("signature is either missing or invalid") {
        return format!(
            "{error}\nNeither shut door is the knob that message names. A \
             COMMUNITY extension cannot load here: this engine sets \
             allow_community_extensions=false at open. An UNSIGNED local build \
             cannot load anywhere: DuckDB's own default keeps \
             allow_unsigned_extensions=false. Both refuse to loosen while the \
             database is running. Why the first one exists: an extension loads \
             onto the shared engine instance OUTSIDE your statement's \
             transaction and is then free to write the drawer that every other \
             caller shares (duckpgq's CREATE PROPERTY GRAPH wrote \
             sql.main.__duckpgq_internal durably). Signed core extensions are \
             not gated, external files are not gated, and your own SET still \
             works."
        );
    }

    // A suggestion fitted to a catalog internal is worse than none: it sends
    // the caller at metadata. Drop the clause, keep every other word.
    let out: String = error
        .lines()
        .filter(|line| !suggests_catalog_internal(line))
        .collect::<Vec<_>>()
        .join("\n");

    if let Some(name) = unknown_table(&out)
        && let Some((_, new)) = RETIRED_NAMES.iter().find(|(old, _)| *old == name)
    {
        return format!("{out}\n`{name}` was renamed to `{new}` — query `{new}` instead.");
    }
    out
}

/// The schemas that make up the face: the latest layer and its history.
const FACE_SCHEMAS: &[&str] = &["main", "hist"];

/// The lines a column miss adds after `DuckDB`'s own words: one
/// `<relation> columns: a, b, c` per face relation the error names or the
/// statement mentions ([`first_mention`]), the named one first and the rest in
/// statement order, each listed once. `DuckDB`'s
/// Did-you-mean offers one or two near names (`about` on `record` offers only
/// `status`), so a caller who guessed a column had no way to learn the real
/// ones short of a schema probe.
///
/// The lists come from the live catalog of `conn` at the moment of the error,
/// never from a constant, so a schema change cannot leave them stale. A
/// relation outside the face (a CTE, a table function, a caller's temp table)
/// adds nothing; any other error, or a catalog read that fails, adds nothing.
/// `DuckDB` aborts the transaction a failed prepare ran in, so the catalog is
/// read on a clone of `conn`, in a transaction of its own; a clone does not
/// inherit the current catalog, so the caller names it.
fn column_lists(conn: &Connection, catalog: Option<&str>, query: &str, error: &str) -> String {
    use std::fmt::Write as _;

    if !is_column_miss(error) {
        return String::new();
    }
    let Some(face) = catalog.and_then(|catalog| face_columns_on_clone(conn, catalog)) else {
        return String::new();
    };
    let text = query.to_ascii_lowercase();
    let mut read: Vec<(usize, &(String, String))> = face
        .keys()
        .filter_map(|key| first_mention(&text, key).map(|at| (at, key)))
        .collect();
    read.sort();
    let mut wanted: Vec<&(String, String)> = Vec::new();
    if let Some(name) = error_relation(error) {
        // The error spells the relation as the statement bound it: an alias
        // names nothing here, and a bare name read from `hist` is that one.
        let name = name.to_lowercase();
        let named = read
            .iter()
            .map(|(_, key)| *key)
            .find(|(_, n)| *n == name)
            .or_else(|| {
                face.get_key_value(&("main".to_owned(), name))
                    .map(|(k, _)| k)
            });
        wanted.extend(named);
    }
    wanted.extend(read.into_iter().map(|(_, key)| key));

    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for key in wanted {
        if !seen.insert(key) {
            continue;
        }
        let (schema, name) = key;
        let columns = &face[key];
        let label = if schema == "main" {
            name.clone()
        } else {
            format!("{schema}.{name}")
        };
        let _ = write!(out, "\n{label} columns: {}", columns.join(", "));
    }
    out
}

/// Whether `DuckDB` refused a column that does not exist. Its two spellings:
/// an unqualified reference (`Referenced column "about" not found in FROM
/// clause!`) and a qualified one (`Table "record" does not have a column
/// named "about"`, `Values list "r" …` through an alias, `… with name …` for
/// an INSERT column list).
fn is_column_miss(error: &str) -> bool {
    error.contains("Binder Error")
        && ((error.contains("Referenced column \"") && error.contains("\" not found"))
            || error.contains("does not have a column"))
}

/// The relation a qualified column miss names: `Table "x"` or `Values
/// list "x"` before `does not have a column`.
fn error_relation(error: &str) -> Option<&str> {
    let head = error.split_once(" does not have a column")?.0;
    let rest = ["Table \"", "Values list \""]
        .iter()
        .find_map(|p| head.rsplit_once(p).map(|(_, r)| r))?;
    rest.strip_suffix('"')
}

/// [`face_columns`] read on a clone of `conn` pointed at `catalog`.
fn face_columns_on_clone(
    conn: &Connection,
    catalog: &str,
) -> Option<BTreeMap<(String, String), Vec<String>>> {
    let clone = conn.try_clone().ok()?;
    let catalog = catalog.replace('"', "\"\"");
    clone.execute_batch(&format!("USE \"{catalog}\"")).ok()?;
    face_columns(&clone).ok()
}

/// Every face relation's columns in catalog order, keyed by
/// `(schema, relation)`, read from `conn` now.
fn face_columns(conn: &Connection) -> duckdb::Result<BTreeMap<(String, String), Vec<String>>> {
    let schemas = FACE_SCHEMAS
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT schema_name, table_name, column_name FROM duckdb_columns() \
         WHERE database_name = current_database() AND NOT internal \
         AND schema_name IN ({schemas}) \
         ORDER BY schema_name, table_name, column_index"
    ))?;
    let mut rows = stmt.query([])?;
    let mut face: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let schema: String = row.get(0)?;
        let table: String = row.get(1)?;
        let column: String = row.get(2)?;
        face.entry((schema, table.to_lowercase()))
            .or_default()
            .push(column);
    }
    Ok(face)
}

/// Where `text` (a statement, ASCII-lowercased) first names the face
/// relation `key` as a whole word: a `hist` relation spelled `hist.<name>`, a
/// `main` one by any other spelling. Not a parser — a name that appears as a
/// column or inside a literal counts too, which costs one extra list line.
fn first_mention(text: &str, (schema, name): &(String, String)) -> Option<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(name.as_str())
        .map(|(at, _)| at)
        .find(|&at| {
            let before = &text[..at];
            let after = &text[at + name.len()..];
            !before.chars().next_back().is_some_and(word)
                && !after.chars().next().is_some_and(word)
                && before.ends_with("hist.") == (schema == "hist")
        })
}

/// Live Unix `(dev, ino)` identity of the on-disk file currently held by a
/// [`SqlStore`], shared with the registry so in-place reopens/swaps
/// (`recover_retired`, `recreate`, `swap_in`) keep detached-handle matching
/// accurate without locking `Mutex<SqlStore>`.
#[derive(Clone, Debug, Default)]
pub struct SqlFileIdentity(Arc<Mutex<Option<(u64, u64)>>>);

impl SqlFileIdentity {
    fn new(id: Option<(u64, u64)>) -> Self {
        Self(Arc::new(Mutex::new(id)))
    }

    /// The current `(dev, ino)` opened by this store, or `None` if unavailable.
    #[must_use]
    pub fn get(&self) -> Option<(u64, u64)> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, id: Option<(u64, u64)>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id;
    }
}

#[derive(Debug)]
struct SqlFencerState {
    fenced: Option<String>,
    detached: bool,
    active_file_ops: usize,
    policy: std::sync::Weak<InstancePolicy>,
    read_gate: std::sync::Weak<ReadGate>,
}

/// RAII scope tracking an active path-mutating or path-checkpointing operation
/// on a [`SqlStore`] so `unregister` can wait off-lock for in-flight file
/// mutations to finish before returning to drawer removal.
struct SqlFileOpGuard {
    fencer: SqlFencer,
}

impl Drop for SqlFileOpGuard {
    fn drop(&mut self) {
        let mut state = self
            .fencer
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_file_ops = state.active_file_ops.saturating_sub(1);
        if state.active_file_ops == 0 {
            self.fencer.0.2.notify_all();
        }
    }
}

/// Lock-free fence, detach-serialization, and read-drain handle for a
/// [`SqlStore`]: allows the registry to retire a detached handle and interrupt
/// its active reads, serialize `unregister` drawer removal against in-flight
/// file mutations without holding map locks, begin a read drain without
/// acquiring `Mutex<SqlStore>` or holding a strong `Arc<Mutex<SqlStore>>` on
/// the quiesce thread, and prevent `recover_retired` / `recreate` / `swap_in` /
/// `checkpoint` / `COMMIT` from touching `&self.file` after detach or fence.
#[derive(Clone, Debug)]
pub struct SqlFencer(Arc<(AtomicBool, Mutex<SqlFencerState>, Condvar)>);

impl SqlFencer {
    fn new(policy: &Arc<InstancePolicy>) -> Self {
        Self(Arc::new((
            AtomicBool::new(false),
            Mutex::new(SqlFencerState {
                fenced: None,
                detached: false,
                active_file_ops: 0,
                policy: Arc::downgrade(policy),
                read_gate: Arc::downgrade(&policy.read_gate),
            }),
            Condvar::new(),
        )))
    }

    /// Atomically install `policy` (and its `read_gate`) if this fencer has
    /// neither been fenced nor detached. If already fenced or detached, retires
    /// `policy` and returns `Err` without overwriting the fencer's state.
    fn try_update_policy(&self, policy: &Arc<InstancePolicy>) -> Result<(), ViewError> {
        let reject_reason = {
            let mut state = self
                .0
                .1
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(reason) = &state.fenced {
                Some(reason.clone())
            } else if state.detached {
                Some("sql cache handle detached from registry".to_owned())
            } else {
                state.policy = Arc::downgrade(policy);
                state.read_gate = Arc::downgrade(&policy.read_gate);
                None
            }
        };
        if let Some(reason) = reject_reason {
            InstancePolicy::retire(policy, &reason);
            return Err(policy_error(reason));
        }
        Ok(())
    }

    /// Whether this store has been fenced by the registry.
    #[must_use]
    pub fn is_fenced(&self) -> bool {
        self.0.0.load(Ordering::Acquire)
    }

    /// Whether this store is currently detached from `sql_stores` in
    /// `sql_closing` (e.g. after `unregister` while held).
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .detached
    }

    /// Mark this handle detached from `sql_stores` (called under `sql_closing`
    /// when `unregister` parks a live handle). Prevents any new path-mutating
    /// or `CHECKPOINT` op from starting until re-promoted.
    pub fn set_detached(&self) {
        let mut state = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.detached = true;
    }

    /// Atomically clear `detached` ONLY when not fenced (Branch-2 same-inode
    /// re-promotion into `sql_stores`) and wake any `wait_file_ops` waiter.
    /// Returns `false` if a concurrent `fence()` already tripped this handle.
    #[must_use]
    pub fn try_clear_detached(&self) -> bool {
        let mut state = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.fenced.is_some() {
            return false;
        }
        state.detached = false;
        self.0.2.notify_all();
        true
    }

    /// Wait off-lock until every path-mutating or `CHECKPOINT` operation that
    /// entered before `set_detached()` has finished (or the handle was
    /// re-promoted into `sql_stores`). Never call while holding registry map
    /// locks or `persistence_gate`.
    pub fn wait_file_ops(&self) {
        let mut state = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.detached && state.active_file_ops > 0 {
            state = self
                .0
                .2
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn begin_file_op(&self, op: &str) -> Result<SqlFileOpGuard, ViewError> {
        let mut state = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reason) = &state.fenced {
            return Err(policy_error(format!("{op}: {reason}")));
        }
        if state.detached {
            return Err(policy_error(format!(
                "{op}: sql cache handle detached from registry"
            )));
        }
        state.active_file_ops = state.active_file_ops.saturating_add(1);
        drop(state);
        Ok(SqlFileOpGuard {
            fencer: self.clone(),
        })
    }

    fn check_not_fenced_or_detached(&self, op: &str) -> Result<(), ViewError> {
        let state = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reason) = &state.fenced {
            return Err(policy_error(format!("{op}: {reason}")));
        }
        if state.detached {
            return Err(policy_error(format!(
                "{op}: sql cache handle detached from registry"
            )));
        }
        Ok(())
    }

    /// Fence this store and retire/interrupt its active `InstancePolicy`.
    pub fn fence(&self, reason: &str) {
        let policy = {
            let mut state = self
                .0
                .1
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.fenced.is_none() {
                state.fenced = Some(reason.to_owned());
            }
            self.0.0.store(true, Ordering::Release);
            state.policy.upgrade()
        };
        if let Some(policy) = policy {
            InstancePolicy::retire(&policy, reason);
        }
    }

    /// Begin a read drain on the store's shared [`ReadGate`] without locking
    /// or holding a strong `Arc<Mutex<SqlStore>>` (or bumping
    /// `InstancePolicy`'s refcount). Returns `None` once the store has dropped.
    #[must_use]
    pub fn begin_read_drain(&self) -> Option<ReadDrainGuard> {
        let gate = self
            .0
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_gate
            .upgrade();
        gate.map(ReadDrainGuard::new)
    }
}

/// Callback fired on drop STRICTLY AFTER [`SqlStore`]'s `DuckDB` connection
/// and `SnapshotReader` source have closed and released the OS file lock.
pub struct SqlCloseHook(Option<Box<dyn FnOnce() + Send>>);

impl SqlCloseHook {
    /// Wrap a one-shot callback to run when this hook drops.
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(f)))
    }
}

impl Drop for SqlCloseHook {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl fmt::Debug for SqlCloseHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlCloseHook").finish_non_exhaustive()
    }
}

/// Tracks whether an open/recreate call actually unlinked or created `&self.file`
/// so a failed `recover_retired` / domain-version `recreate` / `swap_in` updates
/// `opened_file_id` and `unlinked_by_self` from the step that actually succeeded
/// (capturing the new inode while `conn` holds the `DuckDB` lock) and never
/// adopts a foreign lock-holder's inode on a pre-mutation failure.
#[derive(Debug, Clone, Copy)]
enum ReopenPathState {
    /// `&self.file` was neither unlinked nor created by this call.
    Unchanged,
    /// This call unlinked the old inode at `&self.file` and has not created
    /// and locked a replacement file.
    Unlinked,
    /// This call created (and held the `DuckDB` lock on) a replacement file
    /// whose `(dev, ino)` was captured under that lock.
    Created(Option<(u64, u64)>),
}

fn sql_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The fingerprint-pinned append-only cache file, open read-write.
///
/// The holder is the file's single writer for its lifetime (`DuckDB`'s own
/// lock excludes every other process, read-only included — receipt P4).
/// Appends ride the base connection; caller queries run on a [`SqlRead`]'s own
/// clone through the rollback lane. Spill containment
/// ([`apply_spill_containment`]) is applied once at open — the `SET`s are
/// instance-global in `DuckDB`, so every connection inherits it.
///
/// **The store is `!Sync`, and that is load-bearing.** `duckdb::Connection` is
/// `Send` but not `Sync` (`unsafe impl Send for Connection`, and its interior
/// is a `RefCell`), so the store can only be shared between threads behind a
/// `Mutex`. What that mutex must cover is the APPEND and the base connection —
/// not the caller's query, which owns a separate connection of its own. See
/// [`SqlStore::begin_read`] for the split, and why the read's snapshot is
/// pinned before the lock is released.
pub struct SqlStore {
    conn: Connection,
    snapshots: SnapshotReader,
    file: PathBuf,
    /// The engine's own GLOBAL-scope configuration, captured at open, before
    /// any caller could reach this instance — [`SqlRead`]'s restore target.
    ///
    /// **Why captured once and not per call.** The restore has to put back the
    /// ENGINE's values, and it can only do that if its `before` snapshot was
    /// taken when no caller's `SET` was in force. A per-call snapshot could
    /// only promise that while every query ran under the store mutex; the
    /// moment queries overlap, one caller's `SET` becomes another caller's
    /// "engine value" and the restore would make the drift permanent — the
    /// exact starvation of card `sql-set-config-cross-caller-starvation`,
    /// re-opened by the concurrency. Open is the one instant where no caller
    /// exists, so it is the only honest place to read the baseline. It also
    /// drops a 134-row `duckdb_settings()` scan from every served query.
    baseline: Arc<Vec<(String, String)>>,
    policy: Arc<InstancePolicy>,
    /// The `memory_limit` this instance runs under, in bytes; `None` keeps
    /// `DuckDB`'s default (merkle-spec §6.4, the SQL memory policy). Every
    /// reopen of this store's file sets it again.
    memory_limit: Option<u64>,
    /// Optional ceiling on `threads` and `async_threads` for background
    /// instances (e.g. history compaction rebuilds) so they cannot starve
    /// foreground queries or hooks on loaded hosts. Preserved across reopens
    /// of the same `SqlStore` instance.
    max_threads: Option<u64>,
    /// The steady `threads` value currently enforced on this instance.
    threads: u64,
    /// Running geometry of `hist.body_text`'s physical 2,048-row groups, used
    /// to tighten `threads` when a bloated row group would exceed per-thread
    /// ZSTD decompression headroom.
    body_text_rg: BodyTextRg,
    /// Persistence state of `body_text_rg` relative to `hist.body_text_rg`.
    body_text_rg_state: BodyTextRgState,
    /// The rung: the raised `memory_limit` this instance's last escalated
    /// append succeeded under, in bytes (merkle-spec §6.4, the SQL memory
    /// policy). `None` while every append has fit the steady limit, and on
    /// every reopen of the file.
    rung: Option<u64>,
    /// The file's `doc(path, file_rev)` map as of its last append (module
    /// docs § Delta grain); `None` until a sync reads it.
    manifest: Option<Box<Manifest>>,
    /// Whether this instance has committed writes since open (or replayed a
    /// non-empty WAL at open) that have not yet been flushed by an explicit
    /// [`SqlStore::checkpoint`]. Checked alongside the on-disk WAL by
    /// [`SqlStore::is_clean_for_close`] so quiesced handover never triggers an
    /// unbounded implicit `DuckDB` checkpoint on drop.
    uncheckpointed: bool,
    /// Highest monotonic engine generation sequence synced into this store
    /// (in-process, preserved across reopens/swaps). Prevents a late caller
    /// carrying an older generation from reverting the shared store.
    synced_seq: u64,
    /// Highest committed `hist.pin` generation (`0` on an empty cache),
    /// populated at open/reopen and updated in memory immediately after
    /// `COMMIT` succeeds in [`Self::append_batched`] so callers can check
    /// committed state without executing a fallible `DuckDB` query.
    committed_gen: i64,
    /// Monotonic counter incremented immediately after `COMMIT` succeeds in
    /// [`Self::append_batched`] and preserved across [`Self::replace_instance`],
    /// so callers can detect that an append committed a new generation even if
    /// a post-`COMMIT` step failed or a recreate reset `committed_gen`.
    commit_epoch: u64,
    /// Whether an explicit pre-handover [`SqlStore::checkpoint`] failed on this
    /// store; when set, handover close disables `DuckDB`'s implicit shutdown
    /// checkpoint (`PRAGMA disable_checkpoint_on_shutdown`) and drops the handle
    /// without refusing handover, leaving the intact WAL for the successor.
    checkpoint_failed: bool,
    /// Live Unix `(dev, ino)` of `self.file` captured at open and refreshed on
    /// every in-place reopen/swap (`adopt_base` via `replace_instance`). Shared
    /// with the registry so `DetachedSqlHandle` always observes the live inode.
    opened_file_id: SqlFileIdentity,
    /// True ONLY when this store itself unlinked `&self.file` during a failed
    /// `recreate` / reopen while still owned (`!fenced && !detached`) and no
    /// file currently stands at `&self.file` on disk; lets the next
    /// `recover_retired()` recreate cleanly instead of wedging with `Busy`.
    unlinked_by_self: bool,
    /// Shared lock-free fencer updated across `replace_instance`; once fenced,
    /// active reads are interrupted and `recover_retired` refuses to touch
    /// `&self.file`.
    fencer: SqlFencer,
    /// Test-only hook invoked in `Drop` while `self.conn` is still open (after
    /// `Arc::strong_count` reaches 0, before `DuckDB` teardown finishes).
    before_close: Option<SqlCloseHook>,
    /// MUST REMAIN THE FINAL FIELD of `SqlStore`. Rust drops fields in
    /// declaration order after `Drop::drop` returns, so `self.conn` finishes
    /// `DuckDB` shutdown `CHECKPOINT`, database close, and OS file unlock
    /// strictly BEFORE this hook drops and signals `SqlCloseFlight`.
    on_closed: Option<SqlCloseHook>,
}

impl Drop for SqlStore {
    fn drop(&mut self) {
        // Clear SnapshotSlot's cloned Connection before `self.conn` drops so
        // `self.conn` is guaranteed to be the final DuckDB Connection whose
        // drop finishes shutdown CHECKPOINT and file unlock before `on_closed`.
        let mut slot = self
            .snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.source = None;
        drop(slot);

        // If the handle was fenced or detached (all targets), or the drawer
        // file was unlinked or replaced on disk (Unix), disable `DuckDB`'s
        // implicit shutdown checkpoint as defense-in-depth (`Drop` cannot
        // refuse; any PRAGMA error is logged before `self.conn` drops).
        if let Err(err) = self.disable_checkpoint_if_unowned() {
            timing::say!(
                "sql-cache: Drop could not disable shutdown checkpoint on unowned {}: {err}",
                self.file.display()
            );
        }

        if let Some(hook) = self.before_close.take() {
            drop(hook);
        }
        // Never `.take()` `self.on_closed` here: it must drop as the final
        // field AFTER `self.conn` has finished closing.
    }
}

/// Running geometry of `hist.body_text`'s 2,048-row physical groups.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BodyTextRg {
    /// Largest uncompressed byte total of any physical 2,048-row group in
    /// `hist.body_text`.
    max_rg_bytes: u64,
    /// Rows committed into the current open partial tail group
    /// (`0` whenever the last physical row group is full).
    tail_rows: u64,
    /// Uncompressed byte total accumulated in the open partial tail group
    /// (`0` whenever `tail_rows == 0`).
    tail_rg_bytes: u64,
}

/// Persistence state of [`SqlStore::body_text_rg`] relative to
/// `hist.body_text_rg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyTextRgState {
    /// Already written to `hist.body_text_rg` for the current committed pin.
    Persisted,
    /// Real measurement from `measure_body_text_rg` on a pre-upgrade v18 file;
    /// should be persisted on the next append commit or checkpoint.
    MeasuredUnpersisted,
    /// Conservative fallback (`max_rg_bytes == u64::MAX`) from a transient
    /// open-time probe error (OOM / ENOSPC): must NEVER be persisted.
    TransientFallback,
}

impl BodyTextRg {
    fn push(&mut self, text_bytes: u64) {
        if self.tail_rows == 0 {
            self.tail_rg_bytes = 0;
        }
        self.tail_rg_bytes = self.tail_rg_bytes.saturating_add(text_bytes);
        self.tail_rows = self.tail_rows.saturating_add(1);
        self.max_rg_bytes = self.max_rg_bytes.max(self.tail_rg_bytes);
        if self.tail_rows >= SQL_ROW_GROUP_SIZE {
            self.tail_rows = 0;
            self.tail_rg_bytes = 0;
        }
    }
}

/// Per-append transaction tracker for `hist.body_text` physical row groups.
///
/// With `write_buffer_row_group_count=1`, a bulk append (`>= 2,048` rows)
/// landing after a partial tail flushes its own optimistic 2,048-row groups
/// starting at row 0 of the transaction rather than topping up the earlier
/// partial tail, leaving physical groups unaligned with `rowid // 2048`.
/// Tracking both continuation of the existing tail (`aligned`) and fresh
/// transaction-local groups (`txn_local`) guarantees neither merge path
/// under-estimates the physical row-group size.
#[derive(Debug, Default, Clone, Copy)]
struct BodyTextTxn {
    aligned: BodyTextRg,
    txn_local: BodyTextRg,
    txn_rows: u64,
}

impl BodyTextTxn {
    fn new(before: BodyTextRg) -> Self {
        Self {
            aligned: before,
            txn_local: BodyTextRg::default(),
            txn_rows: 0,
        }
    }

    fn push(&mut self, text_bytes: u64) {
        self.aligned.push(text_bytes);
        self.txn_local.push(text_bytes);
        self.txn_rows = self.txn_rows.saturating_add(1);
    }

    fn finish(self) -> BodyTextRg {
        let max_rg_bytes = self.aligned.max_rg_bytes.max(self.txn_local.max_rg_bytes);
        let (tail_rows, tail_rg_bytes) = if self.txn_rows >= SQL_ROW_GROUP_SIZE {
            (self.txn_local.tail_rows, self.txn_local.tail_rg_bytes)
        } else {
            (self.aligned.tail_rows, self.aligned.tail_rg_bytes)
        };
        BodyTextRg {
            max_rg_bytes,
            tail_rows,
            tail_rg_bytes,
        }
    }
}

/// GLOBAL-scope settings as `DuckDB` reports them, `(name, value)`.
type Settings = Vec<(String, String)>;

/// Metadata for one open [`SqlRead`] on a [`SqlStore`] instance, surfaced when
/// a retired instance logs or waits on outstanding reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutstandingRead {
    /// Monotonic per-instance read identifier.
    pub id: u64,
    /// Milliseconds since [`SqlStore::begin_read`] opened this read.
    pub age_ms: u64,
    /// Short blake3 hash of the statement, once execution has begun.
    pub query_hash: Option<String>,
    /// Peer process id of the Unix-socket client, when known.
    pub peer_pid: Option<u32>,
}

impl fmt::Display for OutstandingRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "id={} age_ms={}", self.id, self.age_ms)?;
        if let Some(hash) = &self.query_hash {
            write!(f, " query_hash={hash}")?;
        }
        if let Some(pid) = self.peer_pid {
            write!(f, " peer_pid={pid}")?;
        }
        Ok(())
    }
}

/// Diagnostic snapshot of a retired [`SqlStore`] instance: why it retired, how
/// long ago, and every read still holding it open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementState {
    /// Why the instance was retired.
    pub reason: String,
    /// Milliseconds elapsed since retirement was first recorded.
    pub retired_for_ms: u64,
    /// Number of outstanding `Arc<InstancePolicy>` handles beyond the store's own.
    pub outstanding_handles: usize,
    /// Active reads registered on this instance when sampled.
    pub reads: Vec<OutstandingRead>,
}

impl RetirementState {
    /// Compact bracketed list of active reads for a single log line.
    #[must_use]
    pub fn format_reads(&self) -> String {
        if self.reads.is_empty() {
            return "[]".to_owned();
        }
        let parts: Vec<String> = self.reads.iter().map(ToString::to_string).collect();
        format!("[{}]", parts.join(", "))
    }
}

struct ActiveRead {
    started: Instant,
    query_hash: Option<String>,
    peer_pid: Option<u32>,
    interrupt: Arc<duckdb::InterruptHandle>,
}

struct RetirementInfo {
    reason: String,
    at: Instant,
    retire_logged: bool,
    last_wait_log: Option<Instant>,
}

#[derive(Default)]
struct ReadGateState {
    /// `Some(1)` on a limited store whose `hist.body_text` carries oversized
    /// row groups (`max_rg > SQL_OVERSIZED_BODY_RG_BYTES`, i.e. `> 32 MiB`),
    /// serializing body-text-reading statements in FIFO arrival order so
    /// concurrent client threads cannot stack ZSTD decompression buffers past
    /// `L / 2`, while metadata queries whose plans do not scan `hist.body_text`
    /// bypass the concurrency cap. `None` on clean or unlimited stores.
    limit: Option<usize>,
    /// Active `hist.body_text` statements counted against `limit`.
    active: usize,
    /// Total currently executing SQL statements on this instance (both
    /// body-text and non-body) so an exclusive OOM retry can wait until it
    /// truly runs alone (`active_reads == 0`).
    active_reads: usize,
    /// True while one OOM-failed statement is executing its solo serialized
    /// retry.
    exclusive_active: bool,
    /// FIFO queue of OOM-failed statements waiting to run once alone. While
    /// non-empty or `exclusive_active`, newly arriving reads wait rather than
    /// starving the retry.
    exclusive_waiters: std::collections::VecDeque<u64>,
    next_ticket: u64,
    waiters: std::collections::VecDeque<u64>,
    /// Number of active drain scopes (compaction swap or handover drain).
    /// While `> 0` on a gated store (`limit.is_some()`), ALL arriving reads
    /// (both body-text and metadata) exit immediately with
    /// [`ReadGateAbort::Draining`] instead of stacking behind or racing drain,
    /// while already executing reads finish cleanly. Queued exclusive retries
    /// and reads waiting behind them also abort immediately on drain.
    draining: usize,
}

#[derive(Default)]
struct ReadGate {
    state: Mutex<ReadGateState>,
    cv: Condvar,
}

impl ReadGate {
    fn limit(&self) -> Option<usize> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limit
    }

    fn set_limit(&self, limit: Option<usize>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.limit = limit;
        self.cv.notify_all();
    }
}

/// Scoped guard that wakes and turns away reads queued on a bloated cache's
/// execution gate while compaction swap or handover drain waits for currently
/// executing reads to finish. Holds only the gate (never [`InstancePolicy`] or
/// the store handle), so outstanding-read reference counts stay exact.
pub struct ReadDrainGuard {
    gate: Arc<ReadGate>,
}

impl ReadDrainGuard {
    fn new(gate: Arc<ReadGate>) -> Self {
        {
            let mut state = gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.draining = state.draining.saturating_add(1);
        }
        gate.cv.notify_all();
        Self { gate }
    }
}

impl Drop for ReadDrainGuard {
    fn drop(&mut self) {
        {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.draining = state.draining.saturating_sub(1);
        }
        self.gate.cv.notify_all();
    }
}

impl fmt::Debug for ReadDrainGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadDrainGuard").finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum ReadGateAbort {
    Retired,
    Interrupted,
    Draining,
}

struct ReadPermit<'a> {
    policy: &'a InstancePolicy,
    counted_body: bool,
    counted_read: bool,
    exclusive: bool,
    concurrency_at_start: usize,
}

impl Drop for ReadPermit<'_> {
    fn drop(&mut self) {
        if !self.counted_body && !self.counted_read && !self.exclusive {
            return;
        }
        let mut guard = self
            .policy
            .read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.counted_body {
            guard.active = guard.active.saturating_sub(1);
        }
        if self.counted_read {
            guard.active_reads = guard.active_reads.saturating_sub(1);
        }
        if self.exclusive {
            guard.exclusive_active = false;
        }
        self.policy.read_gate.cv.notify_all();
    }
}

/// Strips leading ASCII whitespace and SQL comments (`-- …\n` and nested
/// `/* … */`), returning `None` on an unclosed block comment.
fn skip_leading_ws_and_comments(sql: &str) -> Option<&str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return None;
            }
            continue;
        }
        break;
    }
    Some(&sql[i..])
}

/// Narrow gate-closing prefilter (never opens the gate — only rejects
/// statements that must stay gated without calling `EXPLAIN`).
///
/// Admits a statement for `EXPLAIN (FORMAT JSON)` planning ONLY when, after
/// leading whitespace/comments, it:
/// 1. is non-empty and contains no `;` after stripping at most one trailing `;`
///    (so `duckdb-rs`'s `prepare()` / `duckdb_extract_statements` can never
///    execute a preceding statement during planning),
/// 2. starts with a whole `SELECT`, `WITH`, `FROM`, or `VALUES` keyword
///    (gating `SET`, `RESET`, `PRAGMA`, `CALL`, `CHECKPOINT`, `DESCRIBE`,
///    `EXPLAIN`, DDL, DML, etc. immediately), and
/// 3. does not contain `pivot` in any ASCII case (dynamic `PIVOT` executes a
///    `SELECT DISTINCT` during `EXPLAIN` binding before `ReadGate`).
pub(crate) fn single_explainable_query(sql: &str) -> Option<&str> {
    let after_lead = skip_leading_ws_and_comments(sql)?;
    let trimmed = after_lead.trim_end();
    let body = trimmed.strip_suffix(';').unwrap_or(trimmed).trim();
    if body.is_empty() || body.contains(';') {
        return None;
    }
    let bytes = body.as_bytes();
    let kw_end = bytes
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'))
        .unwrap_or(bytes.len());
    let kw = &body[..kw_end];
    let allowed_start = kw.eq_ignore_ascii_case("select")
        || kw.eq_ignore_ascii_case("with")
        || kw.eq_ignore_ascii_case("from")
        || kw.eq_ignore_ascii_case("values");
    if !allowed_start {
        return None;
    }
    if body.to_ascii_lowercase().contains("pivot") {
        return None;
    }
    Some(body)
}

/// Returns `true` when a `DuckDB` plan `Table` attribute references
/// `hist.body_text` (e.g. `"\"sql\".hist.body_text"`, `"hist.body_text"`, or
/// `"body_text"`), case-insensitively.
fn table_ref_is_body_text(table: &str) -> bool {
    let last = table.rsplit('.').next().unwrap_or(table);
    let cleaned = last.trim().trim_matches('"');
    cleaned.eq_ignore_ascii_case("body_text")
}

/// Returns `true` when a `DuckDB` physical plan operator name is a config,
/// utility, DDL, DML, or side-effecting operator that must stay gated.
fn is_disallowed_plan_op(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return true;
    }
    matches!(
        upper.as_str(),
        "SET"
            | "SET_VARIABLE"
            | "RESET"
            | "PRAGMA"
            | "CHECKPOINT"
            | "CALL"
            | "ATTACH"
            | "DETACH"
            | "LOAD"
            | "INSTALL"
            | "EXPORT"
            | "COPY"
            | "COPY_TO_FILE"
            | "VACUUM"
            | "TRANSACTION"
            | "EXPLAIN"
            | "EXECUTE"
            | "PREPARE"
            | "DEALLOCATE"
            | "EXTENSION"
            | "SIMPLE_UPDATE"
            | "INVALID"
    ) || upper.starts_with("CREATE_")
        || upper.starts_with("ALTER")
        || upper.starts_with("DROP")
        || upper.starts_with("INSERT")
        || upper.starts_with("UPDATE")
        || upper.starts_with("DELETE")
        || upper.starts_with("MERGE")
        || upper.starts_with("PIVOT")
}

/// Inspects one `DuckDB` `EXPLAIN (FORMAT JSON)` plan node object recursively;
/// returns `true` if it or any child scans `hist.body_text`, uses a disallowed
/// utility/config/DDL op, or is malformed (fail-closed).
fn json_plan_node_reads_body_text(value: &Json) -> bool {
    let Some(map) = value.as_object() else {
        return true;
    };
    let Some(op_name) = map.get("name").and_then(Json::as_str) else {
        return true;
    };
    if is_disallowed_plan_op(op_name) {
        return true;
    }
    if let Some(extra) = map.get("extra_info") {
        if let Some(extra_map) = extra.as_object() {
            if let Some(table_val) = extra_map.get("Table") {
                match table_val.as_str() {
                    Some(t) if table_ref_is_body_text(t) => return true,
                    Some(_) => {}
                    None => return true,
                }
            }
            if let Some(func_val) = extra_map.get("Function") {
                match func_val.as_str() {
                    Some(f)
                        if f.eq_ignore_ascii_case("query")
                            || f.eq_ignore_ascii_case("query_table")
                            || f.eq_ignore_ascii_case("from_query") =>
                    {
                        return true;
                    }
                    Some(_) => {}
                    None => return true,
                }
            }
        } else if !extra.is_null() {
            return true;
        }
    }
    if let Some(children) = map.get("children") {
        let Some(kids) = children.as_array() else {
            return true;
        };
        if kids.iter().any(json_plan_node_reads_body_text) {
            return true;
        }
    }
    false
}

/// Inspects a top-level `DuckDB` `EXPLAIN (FORMAT JSON)` value (which must be
/// a non-empty array of plan node objects). Empty arrays `[]`, non-arrays, and
/// malformed nodes fail closed (`true` = gated).
fn json_plan_reads_body_text(value: &Json) -> bool {
    let Some(items) = value.as_array() else {
        return true;
    };
    if items.is_empty() {
        return true;
    }
    items.iter().any(json_plan_node_reads_body_text)
}

/// Runs `EXPLAIN (FORMAT JSON)` on an already-prefiltered single statement
/// `body`. Any error, empty plan, or unparseable JSON fails closed (`true`).
pub(crate) fn explain_body_on_conn(conn: &Connection, body: &str) -> bool {
    let explain_sql = format!("EXPLAIN (FORMAT JSON) {body}");
    let Ok(mut stmt) = conn.prepare(&explain_sql) else {
        return true;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return true;
    };
    let mut saw_plan = false;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let Ok(plan_json) = row.get::<_, String>(1) else {
                    return true;
                };
                let Ok(parsed) = serde_json::from_str::<Json>(&plan_json) else {
                    return true;
                };
                if json_plan_reads_body_text(&parsed) {
                    return true;
                }
                saw_plan = true;
            }
            Ok(None) => break,
            Err(_) => return true,
        }
    }
    !saw_plan
}

/// Decide from `DuckDB`'s `EXPLAIN (FORMAT JSON)` plan whether `sql` reads
/// `hist.body_text` (directly, via `main.body`, a view, a macro, or `query()`).
/// Applies [`single_explainable_query`] first so non-query/utility/DDL/PIVOT
/// and multi-statement SQL fail closed without calling `EXPLAIN`.
#[cfg(test)]
pub(crate) fn explain_reads_body_text(conn: &Connection, sql: &str) -> bool {
    let Some(body) = single_explainable_query(sql) else {
        return true;
    };
    explain_body_on_conn(conn, body)
}

/// RAII guard unregistering a temporary scratch planning connection from
/// `InstancePolicy::reads` before the connection drops.
struct RegisteredReadGuard<'a> {
    policy: &'a InstancePolicy,
    id: u64,
}

impl Drop for RegisteredReadGuard<'_> {
    fn drop(&mut self) {
        self.policy.unregister_read(self.id);
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only one-shot hook invoked inside `plan_reads_body_text_via_clone`
    /// while the scratch planning connection is registered in `InstancePolicy::reads`.
    static ON_SCRATCH_PLAN_REGISTERED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Plan `sql` on a scratch clone of `conn` (so an `EXPLAIN` error never aborts
/// `conn`'s pinned transaction). Registers the scratch connection's interrupt
/// handle in `policy.reads` and wraps planning in `watched(stop, ...)` so
/// `retire()`, `caller_left`, and drain interrupt slow planning promptly.
/// Fails closed (`true` = gated) on any prefilter, clone, catalog, or plan error.
fn plan_reads_body_text_via_clone(
    policy: &InstancePolicy,
    conn: &Connection,
    sql: &str,
    stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    let Some(body) = single_explainable_query(sql) else {
        return true;
    };
    if policy.is_retired() || stop() {
        return true;
    }
    let Ok(scratch) = conn.try_clone() else {
        return true;
    };
    let interrupt = scratch.interrupt_handle();
    // Declared AFTER `scratch` so `RegisteredReadGuard` drops first and
    // unregisters `interrupt` before `scratch` closes.
    let _registered = RegisteredReadGuard {
        policy,
        id: policy.register_read(&interrupt, None),
    };
    #[cfg(test)]
    if let Some(hook) = ON_SCRATCH_PLAN_REGISTERED.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
    let reads_body = watched(stop, &|| interrupt.interrupt(), || {
        if scratch
            .execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))
            .is_err()
        {
            return true;
        }
        explain_body_on_conn(&scratch, body)
    });
    let _ = scratch.execute_batch("ROLLBACK");
    reads_body
}

/// RAII guard for a FIFO waiter ticket on [`ReadGate`]: ensures any exit
/// (including a panic inside `stop()`) stops the wait timing phase, removes
/// the waiter's ticket from its queue, and wakes the next waiter so no
/// subsequent reader can deadlock behind an orphaned ticket.
struct TicketGuard<'a> {
    gate: &'a ReadGate,
    ticket: u64,
    exclusive: bool,
    wait_span: Option<timing::Phase>,
    armed: bool,
}

impl TicketGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        if let Some(span) = self.wait_span.take() {
            span.stop();
        }
        if self.armed {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let queue = if self.exclusive {
                &mut state.exclusive_waiters
            } else {
                &mut state.waiters
            };
            if let Some(pos) = queue.iter().position(|&t| t == self.ticket) {
                queue.remove(pos);
            }
            self.gate.cv.notify_all();
        }
    }
}

/// Retirement is monotonic and follows every outstanding read handle.
/// Required settings are checked at append entry without excluding queries.
#[derive(Default)]
struct InstancePolicy {
    file: PathBuf,
    memory_limit: Option<u64>,
    retired: AtomicBool,
    reaper_spawned: AtomicBool,
    retirement: Mutex<Option<RetirementInfo>>,
    next_read_id: AtomicU64,
    reads: Mutex<BTreeMap<u64, ActiveRead>>,
    /// Execution-concurrency gate for bloated caches and serialized OOM
    /// retries (merkle-spec §6.4). Wrapped in `Arc` so [`ReadDrainGuard`] can
    /// hold it without bumping `InstancePolicy`'s own reference count.
    read_gate: Arc<ReadGate>,
    /// The engine's steady GLOBAL-scope baseline, shared with every open read
    /// so tightening `threads` after a bloated append takes effect for reads
    /// already in flight as well. Always locked AFTER `raised` when both are
    /// held.
    baseline: Mutex<Arc<Settings>>,
    /// While an append runs escalated ([`SqlStore::raise_memory_limit`]): the
    /// configuration a read ending meanwhile restores, the open-time one with
    /// the raised limit. Its lock orders each read's restore against the
    /// raise and its end, so no read puts the steady limit back under a
    /// running escalation, nor the raised one back after it ended.
    raised: Mutex<Option<Arc<Settings>>>,
    /// What an escalation that could not lower the limit holds (the caller's
    /// reservation, merkle-spec §6.4): kept as long as the instance is.
    parked: Mutex<Vec<Box<dyn Send>>>,
    /// Test-only, one shot: the next restore, its target taken, signals here
    /// and waits 200 ms before restoring (`escalation_tests`).
    #[cfg(test)]
    pause_in_restore: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Test-only sink capturing failed-SQL and OOM-retry engine log lines for
    /// this store instance without interfering with parallel tests.
    #[cfg(test)]
    sql_log_sink: Mutex<Option<Arc<Mutex<Vec<String>>>>>,
}

fn policy_error(message: impl Into<String>) -> ViewError {
    ViewError::Busy(message.into())
}

fn required_writer_setting(name: &str) -> bool {
    matches!(
        name,
        "write_buffer_row_group_count"
            | "allocator_flush_threshold"
            | "lock_configuration"
            | "<config snapshot unavailable>"
    )
}

fn classify_sql_error_kind(message: &str) -> String {
    if is_memory_limit_message(message) {
        return "oom".to_owned();
    }
    if message.starts_with("Interrupt Error") {
        return "interrupt".to_owned();
    }
    if let Some((prefix, _)) = message.split_once(':') {
        let trimmed = prefix.trim();
        if let Some(stem) = trimmed.strip_suffix(" Error") {
            let normalized: String = stem
                .trim()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let normalized = normalized.trim_matches('_');
            if !normalized.is_empty() {
                return normalized.to_owned();
            }
        }
    }
    "sql_error".to_owned()
}

fn sanitize_log_error(message: &str) -> String {
    const MAX_CHARS: usize = 240;
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= MAX_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn format_memory_limit(limit: Option<u64>) -> String {
    match limit {
        None => "default".to_owned(),
        Some(bytes) if bytes >= (1 << 20) && bytes.is_multiple_of(1 << 20) => {
            format!("{}MiB", bytes >> 20)
        }
        Some(bytes) if bytes >= 1024 => format!("{}KiB", bytes.div_ceil(1024)),
        Some(bytes) => format!("{bytes}B"),
    }
}

impl InstancePolicy {
    fn new(file: PathBuf, memory_limit: Option<u64>) -> Self {
        Self {
            file,
            memory_limit,
            ..Self::default()
        }
    }

    fn active_reads(&self) -> usize {
        self.read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_reads
    }

    fn read_peer_pid(&self, id: u64) -> Option<u32> {
        self.reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .and_then(|r| r.peer_pid)
    }

    #[allow(clippy::unused_self)]
    fn emit_sql_query_log(&self, line: &str) {
        timing::say!("{line}");
        #[cfg(test)]
        if let Some(sink) = self
            .sql_log_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.to_owned());
        }
    }

    fn log_failed_sql(
        &self,
        read_id: u64,
        qhash: &str,
        active_reads: usize,
        oom_retried: bool,
        error: &str,
    ) {
        let peer_pid = self
            .read_peer_pid(read_id)
            .map_or_else(|| "none".to_owned(), |p| p.to_string());
        let kind = classify_sql_error_kind(error);
        let limit = format_memory_limit(self.memory_limit);
        let summary = sanitize_log_error(error);
        let line = format!(
            "sql-cache: query failed file={} query_hash={qhash} peer_pid={peer_pid} \
             error_kind={kind} active_reads={active_reads} memory_limit={limit} \
             oom_retried={oom_retried} error={summary:?}",
            self.file.display(),
        );
        self.emit_sql_query_log(&line);
    }

    fn log_oom_retry_succeeded(
        &self,
        read_id: u64,
        qhash: &str,
        first_active_reads: usize,
        first_error: &str,
    ) {
        let peer_pid = self
            .read_peer_pid(read_id)
            .map_or_else(|| "none".to_owned(), |p| p.to_string());
        let limit = format_memory_limit(self.memory_limit);
        let summary = sanitize_log_error(first_error);
        let line = format!(
            "sql-cache: query oom retry succeeded file={} query_hash={qhash} peer_pid={peer_pid} \
             active_reads={first_active_reads} memory_limit={limit} first_error={summary:?}",
            self.file.display(),
        );
        self.emit_sql_query_log(&line);
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn check(&self) -> Result<(), ViewError> {
        if self.is_retired() {
            return Err(policy_error(
                "sql cache instance retired; retry sync after outstanding reads finish",
            ));
        }
        Ok(())
    }

    /// Mark this instance retired (first reason wins) and immediately
    /// interrupt every registered read so it unwinds instead of running to
    /// completion for a result [`SqlRead::finish`] will discard anyway. If
    /// reads are open, spawns one weak-held ticker to re-send interrupts across
    /// `DuckDB`'s statement-start flag resets until every read drops.
    fn retire(this: &Arc<Self>, reason: impl Into<String>) {
        this.retired.store(true, Ordering::Release);
        {
            let mut info = this
                .retirement
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if info.is_none() {
                *info = Some(RetirementInfo {
                    reason: reason.into(),
                    at: Instant::now(),
                    retire_logged: false,
                    last_wait_log: None,
                });
            }
        }
        if this.interrupt_reads() && !this.reaper_spawned.swap(true, Ordering::AcqRel) {
            let weak = Arc::downgrade(this);
            let _ = std::thread::Builder::new()
                .name("sql-retire-interrupt".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(LEAVE_TICK);
                        // Once only the store (or nothing) holds the policy,
                        // do not upgrade `weak` so we never race
                        // `Arc::strong_count == 1`.
                        if weak.strong_count() <= 1 {
                            break;
                        }
                        let still_open = weak.upgrade().is_some_and(|p| p.interrupt_reads());
                        if !still_open {
                            break;
                        }
                    }
                });
        }
        // Wake any reads waiting on the bloated-cache execution gate so they
        // observe retirement immediately instead of sitting out LEAVE_TICK.
        this.read_gate.cv.notify_all();
    }

    fn set_read_limit(&self, limit: Option<usize>) {
        self.read_gate.set_limit(limit);
    }

    fn serializes_reads(&self) -> bool {
        self.read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limit
            == Some(1)
    }

    fn wait_for_exclusive_clear<'a>(
        this: &'a Self,
        stop: &(dyn Fn() -> bool + Sync),
        mut guard: std::sync::MutexGuard<'_, ReadGateState>,
    ) -> Result<ReadPermit<'a>, ReadGateAbort> {
        if !guard.exclusive_active && guard.exclusive_waiters.is_empty() {
            guard.active_reads = guard.active_reads.saturating_add(1);
            let concurrency = guard.active_reads;
            return Ok(ReadPermit {
                policy: this,
                counted_body: false,
                counted_read: true,
                exclusive: false,
                concurrency_at_start: concurrency,
            });
        }
        if guard.draining > 0 {
            return Err(ReadGateAbort::Draining);
        }
        drop(guard);
        let wait_span = timing::op::phase("sql.read_gate.wait");
        let res = loop {
            if this.is_retired() {
                break Err(ReadGateAbort::Retired);
            }
            if stop() {
                break Err(ReadGateAbort::Interrupted);
            }
            let mut guard = this
                .read_gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.draining > 0 {
                break Err(ReadGateAbort::Draining);
            }
            if !guard.exclusive_active && guard.exclusive_waiters.is_empty() {
                guard.active_reads = guard.active_reads.saturating_add(1);
                let concurrency = guard.active_reads;
                break Ok(ReadPermit {
                    policy: this,
                    counted_body: false,
                    counted_read: true,
                    exclusive: false,
                    concurrency_at_start: concurrency,
                });
            }
            let _ = this
                .read_gate
                .cv
                .wait_timeout(guard, LEAVE_TICK)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        };
        wait_span.stop();
        res
    }

    #[allow(clippy::too_many_lines)]
    fn acquire_read_permit<'a>(
        this: &'a Self,
        stop: &(dyn Fn() -> bool + Sync),
        reads_body_text: impl FnOnce() -> bool,
    ) -> Result<ReadPermit<'a>, ReadGateAbort> {
        let mut guard = this
            .read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if this.is_retired() {
            return Err(ReadGateAbort::Retired);
        }
        if stop() {
            return Err(ReadGateAbort::Interrupted);
        }
        let Some(_) = guard.limit else {
            return Self::wait_for_exclusive_clear(this, stop, guard);
        };
        if guard.draining > 0 {
            return Err(ReadGateAbort::Draining);
        }
        // Release the gate lock before invoking DuckDB EXPLAIN so planning
        // never blocks permit transitions or drain notifications.
        drop(guard);
        let needs_body_gate = reads_body_text();

        guard = this
            .read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if this.is_retired() {
            return Err(ReadGateAbort::Retired);
        }
        if stop() {
            return Err(ReadGateAbort::Interrupted);
        }
        if guard.limit.is_some() && guard.draining > 0 {
            return Err(ReadGateAbort::Draining);
        }
        if !needs_body_gate {
            return Self::wait_for_exclusive_clear(this, stop, guard);
        }
        if guard.waiters.is_empty()
            && !guard.exclusive_active
            && guard.exclusive_waiters.is_empty()
            && guard.limit.is_none_or(|cap| guard.active < cap)
        {
            guard.active = guard.active.saturating_add(1);
            guard.active_reads = guard.active_reads.saturating_add(1);
            let concurrency = guard.active_reads;
            return Ok(ReadPermit {
                policy: this,
                counted_body: true,
                counted_read: true,
                exclusive: false,
                concurrency_at_start: concurrency,
            });
        }

        // Contended body-text read: enqueue FIFO ticket under the lock, release
        // the lock before arming `TicketGuard` so `TicketGuard::drop` can never
        // self-deadlock on the gate mutex on any return or panic unwind.
        let ticket = guard.next_ticket;
        guard.next_ticket = guard.next_ticket.wrapping_add(1);
        guard.waiters.push_back(ticket);
        drop(guard);

        let mut ticket_guard = TicketGuard {
            gate: &this.read_gate,
            ticket,
            exclusive: false,
            wait_span: Some(timing::op::phase("sql.read_gate.wait")),
            armed: true,
        };

        loop {
            if this.is_retired() {
                return Err(ReadGateAbort::Retired);
            }
            // Evaluated outside the gate mutex so a panic in `stop()` never
            // poisons the mutex; `ticket_guard` cleans up the ticket on unwind.
            if stop() {
                return Err(ReadGateAbort::Interrupted);
            }
            let mut guard = this
                .read_gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.draining > 0
                && (guard.limit.is_some()
                    || guard.exclusive_active
                    || !guard.exclusive_waiters.is_empty())
            {
                return Err(ReadGateAbort::Draining);
            }
            if guard.waiters.front() == Some(&ticket)
                && !guard.exclusive_active
                && guard.exclusive_waiters.is_empty()
                && guard.limit.is_none_or(|cap| guard.active < cap)
            {
                guard.waiters.pop_front();
                guard.active = guard.active.saturating_add(1);
                guard.active_reads = guard.active_reads.saturating_add(1);
                let concurrency = guard.active_reads;
                ticket_guard.disarm();
                if guard.limit.is_none_or(|cap| guard.active < cap) {
                    this.read_gate.cv.notify_all();
                }
                return Ok(ReadPermit {
                    policy: this,
                    counted_body: true,
                    counted_read: true,
                    exclusive: false,
                    concurrency_at_start: concurrency,
                });
            }
            let _ = this
                .read_gate
                .cv
                .wait_timeout(guard, LEAVE_TICK)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Acquire an exclusive solo read permit in FIFO order so an OOM-failed
    /// statement can run once alone with zero concurrent reads sharing the
    /// `DatabaseInstance` memory pool (merkle-spec §6.4). Honors retirement,
    /// `stop()`, and `ReadDrainGuard` (`draining > 0`).
    fn acquire_exclusive_read_permit<'a>(
        this: &'a Self,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<ReadPermit<'a>, ReadGateAbort> {
        let mut guard = this
            .read_gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if this.is_retired() {
            return Err(ReadGateAbort::Retired);
        }
        if stop() {
            return Err(ReadGateAbort::Interrupted);
        }
        if guard.draining > 0 {
            return Err(ReadGateAbort::Draining);
        }
        if guard.exclusive_waiters.is_empty() && !guard.exclusive_active && guard.active_reads == 0
        {
            guard.exclusive_active = true;
            guard.active_reads = 1;
            return Ok(ReadPermit {
                policy: this,
                counted_body: false,
                counted_read: true,
                exclusive: true,
                concurrency_at_start: 1,
            });
        }
        let ticket = guard.next_ticket;
        guard.next_ticket = guard.next_ticket.wrapping_add(1);
        guard.exclusive_waiters.push_back(ticket);
        drop(guard);

        let mut ticket_guard = TicketGuard {
            gate: &this.read_gate,
            ticket,
            exclusive: true,
            wait_span: Some(timing::op::phase("sql.oom_retry.wait")),
            armed: true,
        };

        loop {
            if this.is_retired() {
                return Err(ReadGateAbort::Retired);
            }
            if stop() {
                return Err(ReadGateAbort::Interrupted);
            }
            let mut guard = this
                .read_gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.draining > 0 {
                return Err(ReadGateAbort::Draining);
            }
            if guard.exclusive_waiters.front() == Some(&ticket)
                && !guard.exclusive_active
                && guard.active_reads == 0
            {
                guard.exclusive_waiters.pop_front();
                guard.exclusive_active = true;
                guard.active_reads = 1;
                ticket_guard.disarm();
                return Ok(ReadPermit {
                    policy: this,
                    counted_body: false,
                    counted_read: true,
                    exclusive: true,
                    concurrency_at_start: 1,
                });
            }
            let _ = this
                .read_gate
                .cv
                .wait_timeout(guard, LEAVE_TICK)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Signal `DuckDB`'s interrupt flag on every registered read handle.
    /// Clones handles out of the lock before calling `interrupt()`.
    /// Returns `true` when at least one read was registered.
    fn interrupt_reads(&self) -> bool {
        let handles: Vec<Arc<duckdb::InterruptHandle>> = {
            let reads = self
                .reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reads.values().map(|r| Arc::clone(&r.interrupt)).collect()
        };
        let any = !handles.is_empty();
        for handle in handles {
            handle.interrupt();
        }
        any
    }

    fn register_read(
        &self,
        interrupt: &Arc<duckdb::InterruptHandle>,
        peer_pid: Option<u32>,
    ) -> u64 {
        let id = self.next_read_id.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut reads = self
                .reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reads.insert(
                id,
                ActiveRead {
                    started: Instant::now(),
                    query_hash: None,
                    peer_pid,
                    interrupt: Arc::clone(interrupt),
                },
            );
        }
        if self.is_retired() {
            interrupt.interrupt();
        }
        id
    }

    fn set_read_query(&self, id: u64, hash: String) {
        let mut reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = reads.get_mut(&id) {
            entry.query_hash = Some(hash);
        }
    }

    fn unregister_read(&self, id: u64) {
        let mut reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads.remove(&id);
    }

    fn snapshot_reads(&self) -> Vec<OutstandingRead> {
        let now = Instant::now();
        let reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads
            .iter()
            .map(|(&id, read)| OutstandingRead {
                id,
                age_ms: u64::try_from(now.saturating_duration_since(read.started).as_millis())
                    .unwrap_or(u64::MAX),
                query_hash: read.query_hash.clone(),
                peer_pid: read.peer_pid,
            })
            .collect()
    }

    fn snapshot_retirement(&self, strong_count: usize) -> Option<RetirementState> {
        if !self.is_retired() {
            return None;
        }
        let (reason, retired_for_ms) = {
            let info = self
                .retirement
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match info.as_ref() {
                Some(info) => (
                    info.reason.clone(),
                    u64::try_from(info.at.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
                None => ("instance retired".to_owned(), 0),
            }
        };
        Some(RetirementState {
            reason,
            retired_for_ms,
            outstanding_handles: strong_count.saturating_sub(1),
            reads: self.snapshot_reads(),
        })
    }

    fn take_retire_log(&self, strong_count: usize) -> Option<RetirementState> {
        if !self.is_retired() {
            return None;
        }
        let (reason, retired_for_ms) = {
            let mut info = self
                .retirement
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = info.get_or_insert_with(|| RetirementInfo {
                reason: "instance retired".to_owned(),
                at: Instant::now(),
                retire_logged: false,
                last_wait_log: None,
            });
            if entry.retire_logged {
                return None;
            }
            entry.retire_logged = true;
            (
                entry.reason.clone(),
                u64::try_from(entry.at.elapsed().as_millis()).unwrap_or(u64::MAX),
            )
        };
        Some(RetirementState {
            reason,
            retired_for_ms,
            outstanding_handles: strong_count.saturating_sub(1),
            reads: self.snapshot_reads(),
        })
    }

    fn take_wait_log(
        &self,
        strong_count: usize,
        min_interval: Duration,
    ) -> Option<RetirementState> {
        if !self.is_retired() {
            return None;
        }
        let now = Instant::now();
        let (reason, retired_for_ms) = {
            let mut info = self
                .retirement
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = info.get_or_insert_with(|| RetirementInfo {
                reason: "instance retired".to_owned(),
                at: now,
                retire_logged: false,
                last_wait_log: None,
            });
            if entry
                .last_wait_log
                .is_some_and(|last| now.saturating_duration_since(last) < min_interval)
            {
                return None;
            }
            entry.last_wait_log = Some(now);
            (
                entry.reason.clone(),
                u64::try_from(now.saturating_duration_since(entry.at).as_millis())
                    .unwrap_or(u64::MAX),
            )
        };
        Some(RetirementState {
            reason,
            retired_for_ms,
            outstanding_handles: strong_count.saturating_sub(1),
            reads: self.snapshot_reads(),
        })
    }

    /// A read's end-of-call restore: toward the raised configuration while an
    /// escalation runs, else toward the instance's current steady baseline.
    ///
    /// When `holding_exclusive` is `false` and `global_config_snapshot` itself
    /// fails with a transient `DuckDB` memory-limit refusal because concurrent
    /// reads currently fill the pool, acquires an exclusive solo permit once so
    /// concurrent reads release memory before retrying the config snapshot —
    /// avoiding a false instance retirement under concurrent OOM bursts.
    fn restore_read_with_stop(
        this: &Arc<Self>,
        conn: &Connection,
        stop: &(dyn Fn() -> bool + Sync),
        holding_exclusive: bool,
    ) -> Result<(), ViewError> {
        let attempt = |allow_oom_retry: bool| -> Result<bool, ViewError> {
            let raised = this
                .raised
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = match raised.as_ref() {
                Some(raised) => Arc::clone(raised),
                None => Arc::clone(
                    &this
                        .baseline
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
            };
            #[cfg(test)]
            this.maybe_pause_in_restore();
            let outcome = restore_global_config_checked(conn, &target);
            drop(raised);
            match outcome {
                RestoreGlobalOutcome::SnapshotOom if allow_oom_retry => Ok(true),
                RestoreGlobalOutcome::SnapshotOom => {
                    Self::retire(
                        this,
                        "configuration restoration failed: <config snapshot unavailable>",
                    );
                    Err(policy_error(
                        "sql cache configuration restoration failed: <config snapshot unavailable>; instance retired",
                    ))
                }
                RestoreGlobalOutcome::Restored(unrestored) => {
                    let bad: Vec<_> = unrestored
                        .into_iter()
                        .filter(|name| required_writer_setting(name))
                        .collect();
                    if !bad.is_empty() {
                        let names = bad.join(", ");
                        Self::retire(this, format!("configuration restoration failed: {names}"));
                        return Err(policy_error(format!(
                            "sql cache configuration restoration failed: {names}; instance retired",
                        )));
                    }
                    Ok(false)
                }
            }
        };

        if attempt(!holding_exclusive)? {
            match Self::acquire_exclusive_read_permit(this, stop) {
                Ok(_exclusive) => {
                    let _ = attempt(false)?;
                }
                Err(ReadGateAbort::Retired) => {
                    return Err(this.check().expect_err("retired policy always refuses"));
                }
                Err(ReadGateAbort::Draining) => {
                    return Err(policy_error(
                        "sql cache is draining for compaction or close; retry",
                    ));
                }
                Err(ReadGateAbort::Interrupted) => {
                    // Caller left before we could verify config restoration; fail closed.
                    let _ = attempt(false)?;
                }
            }
        }
        Ok(())
    }

    fn restore(
        this: &Arc<Self>,
        conn: &Connection,
        baseline: &[(String, String)],
    ) -> Result<(), ViewError> {
        #[cfg(test)]
        this.maybe_pause_in_restore();
        if let Err((names, err)) = Self::restore_inner(conn, baseline) {
            Self::retire(this, format!("configuration restoration failed: {names}"));
            return Err(err);
        }
        Ok(())
    }

    #[cfg(test)]
    fn maybe_pause_in_restore(&self) {
        if let Some(paused) = self
            .pause_in_restore
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = paused.send(());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn restore_inner(
        conn: &Connection,
        baseline: &[(String, String)],
    ) -> Result<(), (String, ViewError)> {
        let unrestored: Vec<_> = restore_global_config(conn, baseline)
            .into_iter()
            .filter(|name| required_writer_setting(name))
            .collect();
        if !unrestored.is_empty() {
            let names = unrestored.join(", ");
            return Err((
                names.clone(),
                policy_error(format!(
                    "sql cache configuration restoration failed: {names}; instance retired",
                )),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only high-water of owned body text staged by one sync on this
    /// thread. The release-build process probe measures total allocation.
    static MAX_STAGED_BODY_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Test-only: flush after every member, so an append refused at a later
    /// member has written earlier batches inside its transaction.
    static FLUSH_EACH_MEMBER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test-only: batches syncs on this thread wrote.
    static FLUSHED_BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn flush_each_member() -> bool {
    FLUSH_EACH_MEMBER.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn flush_each_member() -> bool {
    false
}

#[cfg(test)]
fn note_staged_body_bytes(rows: &Rows) {
    let bytes: usize = rows
        .body
        .iter()
        .filter_map(|row| match row.get(4) {
            Some(Value::Text(text)) => Some(text.len()),
            _ => None,
        })
        .sum();
    MAX_STAGED_BODY_BYTES.with(|peak| peak.set(peak.get().max(bytes)));
}

impl fmt::Debug for SqlStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlStore")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// The physical `ROW_GROUP_SIZE` the cache attaches with (`body-projection.md` §4).
const SQL_ROW_GROUP_SIZE: u64 = 2048;

/// The `memory_limit` each SQL thread is given on a clean cache (merkle-spec
/// §6.4, the SQL memory policy): a cache under L runs at most ⌊L / this⌋
/// threads when no `hist.body_text` row group needs more decompression
/// headroom. 128 MiB/thread bounds a 512 MiB cache (16 GiB desk) to 4 threads,
/// matching `MALLOC_ARENA_MAX = 4` and eliminating 4-concurrent spill/arena
/// blowup without increasing `memory_limit` or changing `ROW_GROUP_SIZE`.
pub const SQL_THREAD_MEMORY: u64 = 128 << 20;

/// Uncompressed `hist.body_text` row-group threshold above which concurrent
/// statement execution serializes to 1 active read on a limited store
/// (`> 32 MiB`, where `DuckDB` 2.0 ZSTD decompression allocates `>= 64 MiB`
/// per scanning thread so `C` concurrent readers could otherwise stack past
/// `L / 2` under `L = 256 MiB`).
const SQL_OVERSIZED_BODY_RG_BYTES: u64 = 32 << 20;

/// The per-thread `memory_limit` floor required to scan a `hist.body_text` row
/// group of `max_body_rg_bytes` uncompressed bytes without running out of memory.
///
/// `DuckDB` 2.0's default ZSTD string compression decompresses a 2,048-row
/// vector into a contiguous buffer rounded up to the next power of two
/// (`next_power_of_two(rg_bytes)` — 256–512 MiB on bloated caches). Requiring
/// twice that allocation per thread keeps worst-case simultaneous decompression
/// at or below `L / 2` whenever `L >= 2 * next_pow2(max_body_rg_bytes)` (with
/// bloated caches serializing concurrent statement execution), leaving the
/// other half of `memory_limit` for join hash tables and buffer-pool pages,
/// while clean/compacted caches (`max_body_rg_bytes <= 64 MiB`) stay at
/// [`SQL_THREAD_MEMORY`].
#[must_use]
pub fn sql_thread_memory_for(max_body_rg_bytes: u64) -> u64 {
    let decompress = if max_body_rg_bytes == 0 {
        0
    } else {
        max_body_rg_bytes
            .checked_next_power_of_two()
            .unwrap_or(u64::MAX)
    };
    SQL_THREAD_MEMORY.max(decompress.saturating_mul(2))
}

/// Whether `max_body_rg_bytes` requires more per-thread decompression headroom
/// than `memory_limit` provides, so [`sql_threads_for`] clamps to 1 thread
/// below `2 * next_pow2(max_body_rg_bytes)` and compaction is required to avoid
/// OOM (merkle-spec §6.4).
#[must_use]
pub fn headroom_exceeds_limit(memory_limit: Option<u64>, max_body_rg_bytes: u64) -> bool {
    memory_limit.is_some_and(|limit| sql_thread_memory_for(max_body_rg_bytes) > limit)
}

/// Whether concurrent statement execution is serialized to 1 active read on a
/// limited store (any physical `hist.body_text` row group `> 32 MiB`, i.e.
/// `2 * next_pow2(max_body_rg_bytes) > 64 MiB`).
///
/// Keeping execution concurrency at `1` lets each single query retain its full
/// intra-query parallelism `T = floor(L / M)` within `L / 2` decompression
/// headroom (`DuckDB`'s worker pool shares `T - 1` workers while each
/// concurrent statement also scans on its own client thread, so `C > 1` would
/// let `T - 1 + C` threads decompress past `L / 2` toward `L`). Trade-off:
/// because the gate keys on total row-group bytes (live + dead), a static
/// live-only cache with a `> 32 MiB` group or a hot cache waiting out
/// compaction cooldown runs concurrent statements serially until the group
/// shrinks or compaction runs; swap and handover drain still wake queued reads
/// immediately so only the executing read bounds drain latency.
fn should_serialize_reads(memory_limit: Option<u64>, max_body_rg_bytes: u64) -> bool {
    memory_limit.is_some() && max_body_rg_bytes > SQL_OVERSIZED_BODY_RG_BYTES
}

fn warn_if_headroom_exceeds_limit(file: &Path, memory_limit: Option<u64>, max_body_rg_bytes: u64) {
    if max_body_rg_bytes == 0 {
        return;
    }
    if let Some(limit) = memory_limit {
        if max_body_rg_bytes == u64::MAX {
            timing::say!(
                "sql-cache: {} row-group probe could not measure under memory_limit {} MiB; \
                 clamped to 1 thread gated — compact cache to avoid OOM",
                file.display(),
                limit >> 20,
            );
            return;
        }
        let per_thread = sql_thread_memory_for(max_body_rg_bytes);
        if per_thread > limit {
            timing::say!(
                "sql-cache: {} max hist.body_text row group ({} MiB) needs {} MiB/thread > \
                 memory_limit {} MiB; clamped to 1 thread — compact cache to avoid OOM",
                file.display(),
                max_body_rg_bytes >> 20,
                per_thread >> 20,
                limit >> 20,
            );
        }
    }
}

/// The steady thread count T of a cache under `memory_limit` whose largest
/// `hist.body_text` row group holds `max_body_rg_bytes` uncompressed bytes
/// (merkle-spec §6.4): available parallelism, bounded so every thread has at
/// least [`sql_thread_memory_for`]`(max_body_rg_bytes)` of `memory_limit`, and
/// always at least 1 thread.
#[must_use]
pub fn sql_threads_for(memory_limit: Option<u64>, max_body_rg_bytes: u64) -> u64 {
    let parallelism = std::thread::available_parallelism()
        .map_or(1, |n| u64::try_from(n.get()).unwrap_or(u64::MAX));
    let per_thread = sql_thread_memory_for(max_body_rg_bytes);
    memory_limit.map_or(parallelism, |limit| {
        parallelism.min((limit / per_thread).max(1))
    })
}

/// The steady thread count T of a clean cache under `memory_limit` (merkle-spec
/// §6.4): equivalent to [`sql_threads_for`]`(memory_limit, 0)`.
#[must_use]
pub fn sql_threads(memory_limit: Option<u64>) -> u64 {
    sql_threads_for(memory_limit, 0)
}

// The prior direct-file opener exposed `current_database() = 'sql'`; keep that
// operator-visible name when the file becomes an attached catalog.
const SQL_CACHE_CATALOG: &str = "sql";

/// Attach the file with a physical row-group size before any cache table is
/// created. `row_group_size` is an ATTACH option, not a runtime `SET` or a
/// `Connection::open_with_flags` option on the vendored `DuckDB` version.
fn open_sql_cache(file: &Path) -> duckdb::Result<Connection> {
    let config = duckdb::Config::default()
        .with("threads", "1")?
        .with("async_threads", "1")?;
    let conn = Connection::open_in_memory_with_flags(config)?;
    let escaped = file.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "ATTACH '{escaped}' AS {SQL_CACHE_CATALOG} (ROW_GROUP_SIZE {SQL_ROW_GROUP_SIZE}); USE {SQL_CACHE_CATALOG}"
    ))?;
    Ok(conn)
}

#[cfg(test)]
thread_local! {
    /// Test-only, one shot: inject a `DuckDB` error message during
    /// [`measure_body_text_rg`] to exercise non-corruption probe failures.
    static INJECT_PROBE_ERROR: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Test-only counter of full [`measure_body_text_rg`] scans on this thread.
    static RG_PROBE_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Measure the existing `hist.body_text` physical row-group byte geometry
/// without reading or decompressing `hist.body_text.text`. `pragma_storage_info`
/// reports `start` relative to each row group (`segment_node.GetRowStart()`), so
/// absolute rowid intervals are computed from the cumulative row count
/// (`max(start + count)` per `row_group_id` across contiguous groups) and joined
/// by range against `hist.body_text.rowid` (with a `rowid // 2048` fallback for
/// any row outside reported intervals) and `hist.body`'s narrow
/// `(span_end - span_start)` lengths.
///
/// Called with `threads=1` after pin and schema validation so the probe itself
/// never triggers parallel ZSTD decompression and never runs against foreign-
/// version files. A memory refusal on an extreme limit answers
/// `max_rg_bytes = u64::MAX` so the store stays safely at 1 thread gated; other
/// errors propagate so [`SqlStore::open_limited`] recreates only on catalog,
/// binder, or corruption errors and otherwise opens conservatively at 1 thread
/// gated without deleting the cache.
fn measure_body_text_rg(conn: &Connection) -> Result<BodyTextRg, ViewError> {
    #[cfg(test)]
    RG_PROBE_CALLS.with(|c| c.set(c.get() + 1));
    #[cfg(test)]
    if let Some(msg) = INJECT_PROBE_ERROR.with(std::cell::Cell::take) {
        let escaped = msg.replace('\'', "''");
        let err = conn
            .query_row(&format!("SELECT error('{escaped}')"), [], |r| {
                r.get::<_, String>(0)
            })
            .expect_err("error() raises");
        return if is_memory_limit_error(&err) {
            Ok(BodyTextRg {
                max_rg_bytes: u64::MAX,
                tail_rows: 0,
                tail_rg_bytes: 0,
            })
        } else {
            Err(ViewError::Duckdb(err))
        };
    }
    let sql = format!(
        "WITH key_bytes AS ( \
             SELECT body_key, \
                    any_value(CASE WHEN span_end > span_start THEN span_end - span_start ELSE 0 END) AS bytes \
             FROM hist.body \
             GROUP BY body_key \
         ), \
         rg_sizes AS ( \
             SELECT row_group_id::BIGINT AS row_group_id, \
                    max(start + count)::BIGINT AS rg_cnt \
             FROM pragma_storage_info('hist.body_text') \
             WHERE column_name = 'body_key' \
             GROUP BY row_group_id \
             HAVING max(start + count) > 0 \
         ), \
         rg_bounds AS ( \
             SELECT row_group_id, \
                    (sum(rg_cnt) OVER (ORDER BY row_group_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) - rg_cnt)::BIGINT AS rg_start, \
                    (sum(rg_cnt) OVER (ORDER BY row_group_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW))::BIGINT AS rg_end \
             FROM rg_sizes \
         ), \
         rgs AS ( \
             SELECT CASE \
                        WHEN rb.row_group_id IS NOT NULL THEN rb.row_group_id \
                        ELSE -1 - (t.rowid // {SQL_ROW_GROUP_SIZE}) \
                    END AS rg, \
                    max(t.rowid)::BIGINT AS max_rowid, \
                    count(*)::UBIGINT AS cnt, \
                    coalesce(sum(b.bytes), 0)::UBIGINT AS rg_bytes \
             FROM hist.body_text t \
             LEFT JOIN rg_bounds rb \
               ON t.rowid >= rb.rg_start AND t.rowid < rb.rg_end \
             LEFT JOIN key_bytes b USING (body_key) \
             GROUP BY 1 \
         ) \
         SELECT \
             coalesce(max(rg_bytes), 0)::UBIGINT, \
             coalesce(arg_max(cnt, max_rowid), 0)::UBIGINT, \
             coalesce(arg_max(rg_bytes, max_rowid), 0)::UBIGINT \
         FROM rgs"
    );
    match conn.query_row(&sql, [], |row| {
        Ok((
            row.get::<_, u64>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, u64>(2)?,
        ))
    }) {
        Ok((max_rg_bytes, last_rg_rows, last_rg_bytes)) => {
            let (tail_rows, tail_rg_bytes) = if last_rg_rows >= SQL_ROW_GROUP_SIZE {
                (0, 0)
            } else {
                (last_rg_rows, last_rg_bytes)
            };
            Ok(BodyTextRg {
                max_rg_bytes,
                tail_rows,
                tail_rg_bytes,
            })
        }
        Err(e) if is_memory_limit_error(&e) => Ok(BodyTextRg {
            max_rg_bytes: u64::MAX,
            tail_rows: 0,
            tail_rg_bytes: 0,
        }),
        Err(e) => Err(ViewError::Duckdb(e)),
    }
}

/// A second connection to the same instance, used only to clone readers.
/// The slot stays stable across instance replacement. Its mutex covers
/// cloning and the swap's last-reader check, never an append or a query.
#[derive(Clone, Default)]
pub struct SnapshotReader(Arc<Mutex<SnapshotSlot>>);

#[derive(Default)]
struct SnapshotSlot {
    source: Option<ReadSource>,
    paused: usize,
}

struct ReadSource {
    conn: Connection,
    policy: std::sync::Weak<InstancePolicy>,
}

impl fmt::Debug for SnapshotReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotReader").finish_non_exhaustive()
    }
}

impl SnapshotReader {
    /// Pin the latest committed generation on the store that supplied this
    /// reader. An empty or closing instance has no snapshot to offer.
    ///
    /// # Errors
    /// Connection, transaction or retirement failure.
    pub fn begin(
        &self,
        shared: &Arc<Mutex<SqlStore>>,
        peer_pid: Option<u32>,
    ) -> Result<Option<SqlRead>, ViewError> {
        let (conn, policy) = {
            let slot = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.paused > 0 {
                return Ok(None);
            }
            let Some(source) = slot.source.as_ref() else {
                return Ok(None);
            };
            let Some(policy) = source.policy.upgrade() else {
                return Ok(None);
            };
            policy.check()?;
            (source.conn.try_clone()?, policy)
        };
        let mut read = SqlStore::pin_read(conn, &policy, peer_pid)?;
        if read.pinned_gen == 0 {
            return Ok(None);
        }
        read.hold = Some(Arc::clone(shared));
        Ok(Some(read))
    }
}

/// Scoped guard that temporarily pauses [`SnapshotReader::begin`] on a
/// [`SqlStore`] so concurrent `snapshot: true` queries cannot open new read
/// transactions while handover drains active reads, runs `CHECKPOINT`, or
/// reopens a retired instance. Holds no `DuckDB` connection and no strong
/// `InstancePolicy` reference, so it never inflates
/// [`SqlStore::wait_for_reads`]'s reference count or holds the old database
/// file open across [`SqlStore::recover_retired`].
pub struct SnapshotReaderPause {
    snapshots: SnapshotReader,
}

impl Drop for SnapshotReaderPause {
    fn drop(&mut self) {
        let mut slot = self
            .snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.paused = slot.paused.saturating_sub(1);
    }
}

impl fmt::Debug for SnapshotReaderPause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paused = self
            .snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paused;
        f.debug_struct("SnapshotReaderPause")
            .field("paused", &(paused > 0))
            .finish_non_exhaustive()
    }
}

impl SqlStore {
    /// Enable concurrent snapshot reads for this store's owner.
    ///
    /// # Errors
    /// The instance cannot supply a spare connection.
    pub fn snapshot_reader(&self) -> Result<SnapshotReader, ViewError> {
        let mut slot = self
            .snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.source.is_none() {
            slot.source = Some(ReadSource {
                conn: self.conn.try_clone()?,
                policy: Arc::downgrade(&self.policy),
            });
        }
        Ok(self.snapshots.clone())
    }

    /// Temporarily pause [`SnapshotReader::begin`] so no new snapshot reads can
    /// start while the caller drains active reads and checkpoints. Restores
    /// admission on drop, including across [`SqlStore::recover_retired`].
    #[must_use]
    pub fn pause_snapshot_reader(&self) -> SnapshotReaderPause {
        self.snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paused += 1;
        SnapshotReaderPause {
            snapshots: self.snapshots.clone(),
        }
    }

    // A reader upgrades the policy under this lock. Check for outstanding
    // reads and close admission in the same critical section.
    fn detach_reader(&self, busy: &str) -> Result<(), ViewError> {
        let mut slot = self
            .snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Arc::strong_count(&self.policy) != 1 {
            return Err(policy_error(busy));
        }
        slot.source.take();
        Ok(())
    }

    fn file_identity_matches_disk(&self) -> bool {
        #[cfg(unix)]
        {
            let disk = sql_file_identity(&self.file);
            if self.unlinked_by_self && disk.is_none() {
                return true;
            }
            let opened = self.opened_file_id.get();
            opened.is_some() && disk == opened
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    fn apply_reopen_path_state(&mut self, state: ReopenPathState) {
        if self.fencer.is_fenced() || self.fencer.is_detached() {
            return;
        }
        match state {
            ReopenPathState::Unchanged => {}
            ReopenPathState::Unlinked => {
                self.opened_file_id.set(None);
                self.unlinked_by_self = true;
            }
            ReopenPathState::Created(id) => {
                self.opened_file_id.set(id);
                self.unlinked_by_self = false;
            }
        }
    }

    fn disable_checkpoint_if_unowned(&mut self) -> Result<(), ViewError> {
        if self.fencer.is_fenced()
            || self.fencer.is_detached()
            || !self.file_identity_matches_disk()
        {
            let _ = self.conn.execute_batch("ROLLBACK");
            if let Err(err) = self.prepare_close_without_checkpoint() {
                self.clear_checkpoint_failed();
                return Err(err);
            }
        }
        Ok(())
    }

    fn note_defense_in_depth_disable_checkpoint(&mut self, op: &str) {
        if let Err(err) = self.prepare_close_without_checkpoint() {
            self.clear_checkpoint_failed();
            timing::say!(
                "sql-cache: {op} defense-in-depth disable_checkpoint failed on {}: {err}",
                self.file.display()
            );
        }
    }

    fn begin_file_op(&mut self, op: &str) -> Result<SqlFileOpGuard, ViewError> {
        let guard = match self.fencer.begin_file_op(op) {
            Ok(guard) => guard,
            Err(err) => {
                // Only disable shutdown checkpoint when permanently fenced; a
                // transient `detached` state is reversible via Branch-2
                // re-promotion (and `Drop` still disables checkpoint if dropped
                // while detached).
                if self.fencer.is_fenced() {
                    self.note_defense_in_depth_disable_checkpoint(op);
                }
                return Err(err);
            }
        };
        if !self.file_identity_matches_disk() {
            self.note_defense_in_depth_disable_checkpoint(op);
            return Err(policy_error(format!(
                "{op}: sql cache file unlinked or replaced on disk"
            )));
        }
        Ok(guard)
    }

    fn verify_file_op_still_valid(&mut self, op: &str) -> Result<(), ViewError> {
        if let Err(err) = self.fencer.check_not_fenced_or_detached(op) {
            if self.fencer.is_fenced() {
                self.note_defense_in_depth_disable_checkpoint(op);
            }
            return Err(err);
        }
        if !self.file_identity_matches_disk() {
            self.note_defense_in_depth_disable_checkpoint(op);
            return Err(policy_error(format!(
                "{op}: sql cache file unlinked or replaced on disk"
            )));
        }
        Ok(())
    }

    fn replace_instance(&mut self, mut next: Self) -> Result<(), ViewError> {
        // Preserve the shared `ReadGate` across instance replacement so any
        // active `ReadDrainGuard` obtained via `SqlFencer::begin_read_drain`
        // (or `SqlStore::begin_read_drain`) stays attached to the live gate.
        // Drop `next`'s temporary `SqlFencer` first so its `Weak<InstancePolicy>`
        // is released and `Arc::get_mut(&mut next.policy)` succeeds uniquely.
        let next_limit = next.policy.read_gate.limit();
        next.fencer = self.fencer.clone();
        Arc::get_mut(&mut next.policy)
            .expect("replacement InstancePolicy must have unique ownership before publish")
            .read_gate = Arc::clone(&self.policy.read_gate);
        if let Err(err) = self.fencer.try_update_policy(&next.policy) {
            // Fenced or detached concurrently during reopen/recreate/swap: skip
            // implicit shutdown checkpoint on the unpublished replacement before drop.
            next.opened_file_id = SqlFileIdentity::new(None);
            if let Err(pragma_err) = next.prepare_close_without_checkpoint() {
                timing::say!(
                    "sql-cache: replace_instance could not disable shutdown checkpoint on \
                     unpublished {}: {pragma_err}",
                    next.file.display()
                );
            }
            return Err(err);
        }
        self.policy.read_gate.set_limit(next_limit);
        next.snapshots = std::mem::take(&mut self.snapshots);
        next.synced_seq = self.synced_seq;
        next.commit_epoch = self.commit_epoch;
        // Detach the displaced `self` from the shared identity cell BEFORE
        // publishing `next`'s inode, so old `SqlStore::drop` never observes
        // `next`'s inode as its own and never runs a path-based shutdown
        // checkpoint against `next`'s WAL.
        let shared_file_id = self.opened_file_id.clone();
        let next_file_id = next.opened_file_id.get();
        self.opened_file_id = SqlFileIdentity::new(None);
        shared_file_id.set(next_file_id);
        next.opened_file_id = shared_file_id;
        next.on_closed = self.on_closed.take();
        next.before_close = self.before_close.take();
        *self = next;
        if Arc::strong_count(&self.snapshots.0) > 1 {
            self.snapshot_reader()?;
        }
        Ok(())
    }

    /// Shared live Unix `(dev, ino)` identity cell for this store.
    #[must_use]
    pub fn file_identity(&self) -> SqlFileIdentity {
        self.opened_file_id.clone()
    }

    /// Shared lock-free fencer for this store.
    #[must_use]
    pub fn fencer(&self) -> SqlFencer {
        self.fencer.clone()
    }

    /// Install a callback that runs strictly after `self.conn` has finished
    /// dropping (`DuckDB` shutdown `CHECKPOINT` + close + OS unlock). Preserved
    /// across in-place reopens/swaps (`recover_retired`, `recreate`, `swap_in`).
    pub fn set_on_closed(&mut self, hook: SqlCloseHook) {
        self.on_closed = Some(hook);
    }

    /// Test helper: install a callback invoked inside `SqlStore::drop` BEFORE
    /// `self.conn` drops (after `Arc::strong_count` hits 0).
    #[doc(hidden)]
    pub fn set_before_close_hook(&mut self, hook: SqlCloseHook) {
        self.before_close = Some(hook);
    }

    /// Open the cache file at `file`, creating and initialising it when
    /// absent. A file that cannot be opened, has no readable pin ledger, or
    /// was written under a different [`CACHE_SCHEMA_VERSION`] is deleted and
    /// recreated empty — the cache is a pure function of the corpus, so
    /// deletion is always a correct repair. A file held by another process
    /// (the `DuckDB` lock) is an error — the caller degrades down its ladder.
    ///
    /// # Errors
    /// The file (or its recreation) cannot be opened — most commonly the
    /// `DuckDB` inter-process lock held elsewhere — or the DDL fails.
    pub fn open(file: &Path) -> Result<SqlStore, ViewError> {
        Self::open_limited(file, None)
    }

    /// [`SqlStore::open`] under a `memory_limit` of `memory_limit` bytes, or
    /// `DuckDB`'s default for `None` (merkle-spec §6.4, the SQL memory policy).
    /// The limit is set before the restore baseline is taken, so a caller's
    /// own `SET` of it lasts only that call.
    ///
    /// # Errors
    /// As [`SqlStore::open`].
    pub fn open_limited(file: &Path, memory_limit: Option<u64>) -> Result<SqlStore, ViewError> {
        Self::open_limited_with_max_threads(file, memory_limit, None)
    }

    /// [`SqlStore::open_limited`] with an optional ceiling on `threads` and
    /// `async_threads` (clamped to at least 1). Used by background compaction
    /// rebuilds so a second `DuckDB` instance cannot saturate a loaded host's
    /// CPUs alongside foreground queries and hooks.
    ///
    /// # Errors
    /// As [`SqlStore::open`].
    pub fn open_limited_with_max_threads(
        file: &Path,
        memory_limit: Option<u64>,
        max_threads: Option<u64>,
    ) -> Result<SqlStore, ViewError> {
        let mut path_state = ReopenPathState::Unchanged;
        Self::open_limited_with_max_threads_tracked(
            file,
            memory_limit,
            max_threads,
            &mut path_state,
        )
    }

    fn open_limited_with_max_threads_tracked(
        file: &Path,
        memory_limit: Option<u64>,
        max_threads: Option<u64>,
        path_state: &mut ReopenPathState,
    ) -> Result<SqlStore, ViewError> {
        let max_threads = max_threads.map(|cap| cap.max(1));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(ViewError::Io)?;
        }
        let fresh = !file.exists();
        let had_wal_at_open = wal_nonempty(file);
        let attach_span = timing::op::phase("sql.open.attach");
        let conn = match open_sql_cache(file) {
            Ok(conn) => {
                attach_span.stop();
                if fresh {
                    *path_state = ReopenPathState::Created(sql_file_identity(file));
                }
                conn
            }
            // Unopenable and absent-lock: a torn/corrupt file. The DuckDB
            // lock error must NOT be repaired by deletion (a live holder
            // owns the file) — it is detectable by its message.
            Err(e) => {
                attach_span.stop_as("sql.open.attach.err");
                if is_lock_error(&e) || is_memory_limit_error(&e) {
                    return Err(ViewError::Duckdb(e));
                }
                return Self::recreate_tracked(file, memory_limit, max_threads, path_state);
            }
        };
        let schema_span = timing::op::phase("sql.open.schema");
        let mut store = Self::adopt_base(conn, file, memory_limit, max_threads, had_wal_at_open)?;
        if fresh {
            init_cache_schema(&store.conn)?;
            store.uncheckpointed = true;
            store.body_text_rg_state = BodyTextRgState::Persisted;
            schema_span.stop();
            let fin_span = timing::op::phase("sql.open.finalize");
            let out = Self::finalize_open(store, BodyTextRg::default(), 0);
            fin_span.stop();
            return out;
        }
        let open_schema = Self::classify_open_schema(&store)?;
        schema_span.stop();
        if let Some((body_text_rg, rg_state)) =
            Self::resolve_body_text_rg_at_open(&store, &open_schema)
        {
            store.body_text_rg_state = rg_state;
            if let OpenSchema::MigrateV17(ref pin) = open_schema {
                let persist_rg =
                    (rg_state != BodyTextRgState::TransientFallback).then_some(body_text_rg);
                match migrate_v17_to_v18(&store.conn, pin, persist_rg) {
                    Ok(()) => {
                        // Do NOT cluster multi-generation hist.frontmatter
                        // synchronously during open() at threads=1; cold builds
                        // and background compaction cluster the live-only gen-1
                        // table off the hot open path.
                        store.uncheckpointed = true;
                        if persist_rg.is_some() {
                            store.body_text_rg_state = BodyTextRgState::Persisted;
                        }
                        let fin_span = timing::op::phase("sql.open.finalize");
                        let out = Self::finalize_open(store, body_text_rg, pin.generation + 1);
                        fin_span.stop();
                        return out;
                    }
                    Err(ViewError::Duckdb(ref e))
                        if is_corrupt_or_schema_error(e) || is_memory_limit_error(e) =>
                    {
                        timing::say!(
                            "sql-cache: {} v17 → v18 migration fell back to recreate ({e})",
                            store.file.display(),
                        );
                    }
                    Err(err) => return Err(err),
                }
            } else {
                let committed_gen = match &open_schema {
                    OpenSchema::Current(pin) => pin.generation,
                    OpenSchema::MigrateV17(pin) => pin.generation + 1,
                    OpenSchema::Recreate => 0,
                };
                let fin_span = timing::op::phase("sql.open.finalize");
                let out = Self::finalize_open(store, body_text_rg, committed_gen);
                fin_span.stop();
                return out;
            }
        }
        drop(store);
        Self::recreate_tracked(file, memory_limit, max_threads, path_state)
    }

    /// Resolve `hist.body_text`'s row-group geometry at open: O(1) lookup from
    /// `hist.body_text_rg` when stamped at `pin.generation` (after verifying
    /// `hist.body` and `hist.body_text` exist in the catalog), falling back to
    /// [`measure_body_text_rg`] only for pre-existing uncached files or v17
    /// upgrades. Returns `None` when the file should be recreated.
    fn resolve_body_text_rg_at_open(
        store: &SqlStore,
        open_schema: &OpenSchema,
    ) -> Option<(BodyTextRg, BodyTextRgState)> {
        let rg_span = timing::op::phase("sql.open.rg_probe");
        let fallback = || {
            (
                BodyTextRg {
                    max_rg_bytes: u64::MAX,
                    tail_rows: 0,
                    tail_rg_bytes: 0,
                },
                BodyTextRgState::TransientFallback,
            )
        };
        match open_schema {
            OpenSchema::Recreate => {
                rg_span.stop();
                return None;
            }
            OpenSchema::Current(pin) => match read_cached_body_text_rg(&store.conn, pin.generation)
            {
                Ok(Some(rg)) => match body_tables_present(&store.conn) {
                    Ok(true) => {
                        rg_span.stop_as("sql.open.rg_cached");
                        return Some((rg, BodyTextRgState::Persisted));
                    }
                    Ok(false) => {
                        rg_span.stop_as("sql.open.rg_cached.corrupt");
                        return None;
                    }
                    Err(ViewError::Duckdb(ref e)) if is_corrupt_or_schema_error(e) => {
                        rg_span.stop_as("sql.open.rg_cached.corrupt");
                        return None;
                    }
                    Err(err) => {
                        rg_span.stop_as("sql.open.rg_cached.err");
                        timing::say!(
                            "sql-cache: {} body table check failed ({err}); opening at 1 thread \
                             gated without recreating",
                            store.file.display(),
                        );
                        return Some(fallback());
                    }
                },
                Ok(None) => {}
                Err(ViewError::Duckdb(ref e)) if is_corrupt_or_schema_error(e) => {
                    rg_span.stop_as("sql.open.rg_cached.corrupt");
                    return None;
                }
                Err(err) => {
                    rg_span.stop_as("sql.open.rg_cached.err");
                    timing::say!(
                        "sql-cache: {} cached row-group read failed ({err}); opening at 1 thread \
                         gated without recreating",
                        store.file.display(),
                    );
                    return Some(fallback());
                }
            },
            OpenSchema::MigrateV17(_) => {}
        }
        match measure_body_text_rg(&store.conn) {
            Ok(rg) => {
                rg_span.stop();
                let state = if rg.max_rg_bytes == u64::MAX {
                    BodyTextRgState::TransientFallback
                } else {
                    BodyTextRgState::MeasuredUnpersisted
                };
                Some((rg, state))
            }
            Err(ViewError::Duckdb(ref e)) if is_corrupt_or_schema_error(e) => {
                rg_span.stop_as("sql.open.rg_probe.corrupt");
                None
            }
            Err(err) => {
                rg_span.stop_as("sql.open.rg_probe.err");
                // Spill IO (e.g. ENOSPC) or an unrecognized transient error
                // must not destroy a valid cache (or a freshly compacted file
                // in `swap_in`): keep it and open conservatively at 1 thread
                // gated without persisting the sentinel fallback.
                timing::say!(
                    "sql-cache: {} row-group probe failed ({err}); opening at 1 thread gated \
                     without recreating",
                    store.file.display(),
                );
                Some(fallback())
            }
        }
    }

    fn classify_open_schema(store: &SqlStore) -> Result<OpenSchema, ViewError> {
        // Inspect the raw latest hist.pin row (including the atomic gen-0
        // schema sentinel written by init_cache_schema). An unpinned file with
        // no pin row (pre-sentinel v17 empty file or interrupted init) always
        // recreates cleanly and instantly.
        match store.raw_pin() {
            Ok(Some(pin)) if pin.cache_schema_version == CACHE_SCHEMA_VERSION => {
                Ok(OpenSchema::Current(pin))
            }
            Ok(Some(pin))
                if pin.generation > 0
                    && pin.cache_schema_version == MIGRATABLE_V17_SCHEMA_VERSION =>
            {
                Ok(OpenSchema::MigrateV17(pin))
            }
            Err(ViewError::Duckdb(e)) if !is_corrupt_or_schema_error(&e) => {
                Err(ViewError::Duckdb(e))
            }
            Ok(Some(_) | None) | Err(_) => Ok(OpenSchema::Recreate),
        }
    }

    /// Delete the file (and its WAL) and open a fresh, initialised one.
    fn recreate(
        file: &Path,
        memory_limit: Option<u64>,
        max_threads: Option<u64>,
    ) -> Result<SqlStore, ViewError> {
        let mut path_state = ReopenPathState::Unchanged;
        Self::recreate_tracked(file, memory_limit, max_threads, &mut path_state)
    }

    fn recreate_tracked(
        file: &Path,
        memory_limit: Option<u64>,
        max_threads: Option<u64>,
        path_state: &mut ReopenPathState,
    ) -> Result<SqlStore, ViewError> {
        match std::fs::remove_file(file) {
            Ok(()) => {
                *path_state = ReopenPathState::Unlinked;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ViewError::Io(e)),
        }
        let _ = std::fs::remove_file(wal_path(file));
        let conn = match open_sql_cache(file) {
            Ok(conn) => {
                *path_state = ReopenPathState::Created(sql_file_identity(file));
                conn
            }
            Err(e) => {
                // Never stat `file` unlocked on `open_sql_cache` failure: fail
                // closed with the prior `Unlinked` / `Unchanged` state so a
                // racing foreign file or directory at `file` is never adopted.
                return Err(ViewError::Duckdb(e));
            }
        };
        init_cache_schema(&conn)?;
        let mut store = Self::adopt_base(conn, file, memory_limit, max_threads, true)?;
        store.body_text_rg_state = BodyTextRgState::Persisted;
        Self::finalize_open(store, BodyTextRg::default(), 0)
    }

    /// Apply pure instance-global settings on a freshly-opened connection,
    /// leaving `threads=1` until schema validation and the row-group probe
    /// finish. Touches no table data.
    fn adopt_base(
        conn: Connection,
        file: &Path,
        memory_limit: Option<u64>,
        max_threads: Option<u64>,
        dirty: bool,
    ) -> Result<SqlStore, ViewError> {
        let policy = Arc::new(InstancePolicy::new(file.to_path_buf(), memory_limit));
        let fencer = SqlFencer::new(&policy);
        let store = SqlStore {
            conn,
            snapshots: SnapshotReader::default(),
            file: file.to_path_buf(),
            baseline: Arc::new(Vec::new()),
            policy,
            memory_limit,
            max_threads,
            threads: 1,
            body_text_rg: BodyTextRg::default(),
            body_text_rg_state: BodyTextRgState::MeasuredUnpersisted,
            rung: None,
            manifest: None,
            uncheckpointed: dirty || wal_nonempty(file),
            synced_seq: 0,
            committed_gen: 0,
            commit_epoch: 0,
            checkpoint_failed: false,
            opened_file_id: SqlFileIdentity::new(sql_file_identity(file)),
            unlinked_by_self: false,
            fencer,
            before_close: None,
            on_closed: None,
        };
        apply_spill_containment(&store.conn, &store.spill_dir())?;
        // One completed 2,048-row group is eligible for optimistic disk
        // flush inside the single append transaction. Keep this in the
        // open-time baseline, checked before each append transaction.
        store.conn.execute_batch(
            "SET write_buffer_row_group_count=1; SET allocator_flush_threshold='0B';",
        )?;
        apply_extension_gate(&store.conn)?;
        if let Some(bytes) = memory_limit {
            store
                .conn
                .execute_batch(&format!("SET memory_limit='{}KiB';", bytes.div_ceil(1024)))?;
        }
        // Keep threads=1 and async_threads=1 until the row-group probe runs so
        // opening a bloated cache cannot OOM or spawn 4*nproc async threads.
        store
            .conn
            .execute_batch("SET threads=1; SET async_threads=1;")?;
        Ok(store)
    }

    /// Steady `threads` / `async_threads` for `max_rg_bytes` under this
    /// store's `memory_limit` and optional `max_threads` cap.
    fn target_threads(&self, max_rg_bytes: u64) -> u64 {
        let steady = sql_threads_for(self.memory_limit, max_rg_bytes);
        self.max_threads
            .map_or(steady, |cap| steady.min(cap.max(1)))
    }

    /// Set steady `threads` and `async_threads` from `body_text_rg`, configure
    /// the bloated-cache read gate, and capture the open-time GLOBAL restore
    /// baseline before publishing the store (see [`SqlStore::baseline`]).
    fn finalize_open(
        mut store: SqlStore,
        body_text_rg: BodyTextRg,
        committed_gen: i64,
    ) -> Result<SqlStore, ViewError> {
        let has_pin_meta: i64 = store.conn.query_row(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_catalog = ? AND table_schema = 'hist' AND table_name = 'pin_meta'",
            [SQL_CACHE_CATALOG],
            |row| row.get(0),
        )?;
        if has_pin_meta == 0 {
            store.conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS hist.pin_meta \
                 (gen BIGINT PRIMARY KEY, sampled_utc_ms BIGINT NOT NULL);",
            )?;
            store.uncheckpointed = true;
        }
        warn_if_headroom_exceeds_limit(&store.file, store.memory_limit, body_text_rg.max_rg_bytes);
        let threads = store.target_threads(body_text_rg.max_rg_bytes);
        store.conn.execute_batch(&format!(
            "SET threads={threads}; SET async_threads={threads};"
        ))?;
        let baseline = Arc::new(global_config_snapshot(&store.conn)?);
        *store
            .policy
            .baseline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&baseline);
        store.policy.set_read_limit(
            should_serialize_reads(store.memory_limit, body_text_rg.max_rg_bytes).then_some(1),
        );
        store.baseline = baseline;
        store.threads = threads;
        store.body_text_rg = body_text_rg;
        store.committed_gen = committed_gen;
        Ok(store)
    }

    /// Whether this instance has been retired and awaits reopen once its
    /// outstanding reads drain.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.policy.is_retired()
    }

    /// Re-signal `DuckDB`'s interrupt flag on every open read of this instance.
    pub fn interrupt_reads(&self) {
        let _ = self.policy.interrupt_reads();
    }

    /// Snapshot of this instance's retirement state and open reads, or `None`
    /// while the instance is live.
    #[must_use]
    pub fn retirement_state(&self) -> Option<RetirementState> {
        self.policy
            .snapshot_retirement(Arc::strong_count(&self.policy))
    }

    /// Snapshot of this instance's retirement state once per retired instance,
    /// so the caller logs retirement exactly once.
    pub fn take_retire_log(&self) -> Option<RetirementState> {
        self.policy.take_retire_log(Arc::strong_count(&self.policy))
    }

    /// Rate-limited snapshot of this instance's retirement state while waiting
    /// on outstanding reads.
    pub fn take_wait_log(&self, min_interval: Duration) -> Option<RetirementState> {
        self.policy
            .take_wait_log(Arc::strong_count(&self.policy), min_interval)
    }

    /// Reopen only after all handles on the retired instance are gone. The
    /// old connection must close before ATTACH opens the same file in a new
    /// instance; keep retirement set if reopening fails so retries stay safe.
    ///
    /// # Errors
    /// [`ViewError::Busy`] while any read handle on the retired instance is
    /// still open (re-interrupting every registered read first), or a `DuckDB`
    /// / I/O failure if reopening the file fails.
    pub fn recover_retired(&mut self) -> Result<(), ViewError> {
        if self.fencer.is_fenced() {
            self.note_defense_in_depth_disable_checkpoint("sql cache reopen");
            return Err(policy_error(
                "sql cache handle detached from registry; refusing reopen",
            ));
        }
        if self.policy.check().is_ok() {
            return Ok(());
        }
        let _file_op = self.begin_file_op("sql cache reopen")?;
        InstancePolicy::retire(&self.policy, "instance retired");
        self.snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source
            .take();
        if Arc::strong_count(&self.policy) != 1 {
            // Re-signal every open read in case an earlier interrupt landed
            // across a statement-start flag reset.
            let _ = self.policy.interrupt_reads();
            return Err(policy_error(
                "sql cache instance retired with outstanding reads; retry after they finish",
            ));
        }
        self.disable_checkpoint_if_unowned()?;
        drop(std::mem::replace(
            &mut self.conn,
            Connection::open_in_memory()?,
        ));
        self.verify_file_op_still_valid("sql cache reopen")?;
        let mut path_state = ReopenPathState::Unchanged;
        match Self::open_limited_with_max_threads_tracked(
            &self.file,
            self.memory_limit,
            self.max_threads,
            &mut path_state,
        ) {
            Ok(next) => self.replace_instance(next),
            Err(err) => {
                self.apply_reopen_path_state(path_state);
                Err(err)
            }
        }
    }

    /// The file's current committed pin (`gen > 0`), `None` for a fresh
    /// (never-appended) file carrying only the `gen = 0` schema sentinel.
    ///
    /// # Errors
    /// The pin ledger cannot be read (treated by [`SqlStore::open`] as a
    /// delete-and-recreate condition).
    pub fn pin(&self) -> Result<Option<Pin>, ViewError> {
        self.pin_query(
            "SELECT gen, fingerprint, cache_schema_version, base_fold \
             FROM hist.pin WHERE gen > 0 ORDER BY gen DESC LIMIT 1",
        )
    }

    /// Raw highest-generation row in `hist.pin`, including the `gen = 0`
    /// schema sentinel written by `init_cache_schema`.
    fn raw_pin(&self) -> Result<Option<Pin>, ViewError> {
        self.pin_query(
            "SELECT gen, fingerprint, cache_schema_version, base_fold \
             FROM hist.pin ORDER BY gen DESC LIMIT 1",
        )
    }

    fn pin_query(&self, sql: &str) -> Result<Option<Pin>, ViewError> {
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        match rows.next()? {
            Some(row) => Ok(Some(Pin {
                generation: row.get(0)?,
                fingerprint: row.get(1)?,
                cache_schema_version: row.get(2)?,
                base_fold: row.get(3)?,
            })),
            None => Ok(None),
        }
    }

    /// Bring the file to `fingerprint`: no-op when already pinned there
    /// (`Ok(None)`), else ONE append transaction — added/changed docs' rows
    /// plus resolution-affected re-projections at `gen+1`, tombstones for
    /// removed paths, the pin row last (module docs § Delta grain). A crash
    /// mid-append rolls back whole: the file is at the old pin or the new
    /// pin, never between, and the retry re-derives the same delta.
    ///
    /// A pin whose fingerprint version prefix (`b3b:` …) differs from the
    /// live fingerprint's names a domain-rule change: the file is deleted and
    /// cold-rebuilt (same hex under a different prefix must never compare
    /// equal, so an append over it would version-mix).
    ///
    /// `docs`/`corpus`/`mounts`/`exclusion` are [`crate::build_memory_rooted`]'s
    /// inputs, whole — the delta needs the full corpus index for link
    /// resolution even though it re-projects only the delta docs.
    ///
    /// # Errors
    /// Any `DuckDB` failure (the transaction is rolled back first).
    pub fn sync(
        &mut self,
        docs: &model::Docs,
        corpus: &model::RootedCorpus<'_>,
        mounts: Option<&addr::MountSet>,
        exclusion: Option<ExclusionProbe<'_>>,
        fingerprint: &str,
        base: Option<&BaseWalk<'_>>,
    ) -> Result<Option<AppendCounts>, ViewError> {
        self.sync_catalog(
            &model::catalog::EagerCatalog::new(docs),
            corpus,
            mounts,
            exclusion,
            fingerprint,
            base,
        )
    }

    /// Project one complete immutable generation with at most one body lease
    /// at a time. Membership/name lookup does not hydrate targets. The caller
    /// supplies a fingerprint and rooted metadata from that same generation.
    ///
    /// # Errors
    /// Backing, admission, revision or SQL failure. A known member cannot be
    /// silently skipped. Every batch and the pin roll back together on a
    /// projection fault, leaving the old generation available for retry.
    /// A fingerprint-domain change still recreates the cache as in `sync`.
    pub fn sync_catalog(
        &mut self,
        docs: &dyn model::catalog::DocumentCatalog,
        corpus: &dyn model::catalog::NameCorpus,
        mounts: Option<&addr::MountSet>,
        exclusion: Option<ExclusionProbe<'_>>,
        fingerprint: &str,
        base: Option<&BaseWalk<'_>>,
    ) -> Result<Option<AppendCounts>, ViewError> {
        self.sync_catalog_at(docs, corpus, mounts, exclusion, fingerprint, base, None)
    }

    /// [`Self::sync_catalog`] carrying the UTC epoch milliseconds at which the
    /// engine sampled the corpus for this generation (persisted outside
    /// `DuckDB`'s naive `TIMESTAMP` so `sql.snapshot.age` survives cold reopen
    /// and loaded `icu` without timezone shift).
    ///
    /// # Errors
    /// As [`Self::sync_catalog`].
    #[allow(clippy::too_many_lines)]
    #[expect(
        clippy::too_many_arguments,
        reason = "projection inputs plus optional sample epoch carried from the engine"
    )]
    pub fn sync_catalog_at(
        &mut self,
        docs: &dyn model::catalog::DocumentCatalog,
        corpus: &dyn model::catalog::NameCorpus,
        mounts: Option<&addr::MountSet>,
        exclusion: Option<ExclusionProbe<'_>>,
        fingerprint: &str,
        base: Option<&BaseWalk<'_>>,
        sampled_utc_ms: Option<i64>,
    ) -> Result<Option<AppendCounts>, ViewError> {
        self.recover_retired()?;
        let base_fold = base.map(|b| b.fold);
        let mut pin = match self.pin() {
            Ok(pin) => pin,
            Err(err) => {
                if is_invalidated_view_error(&err) {
                    self.retire_invalidated("sql cache invalidated before sync");
                }
                return Err(err);
            }
        };
        if let Some(p) = &pin
            && fingerprint_version(&p.fingerprint) != fingerprint_version(fingerprint)
        {
            let _file_op = self.begin_file_op("sql cache domain recreate")?;
            self.detach_reader("sql cache domain change awaits outstanding reads")?;
            // Retire and close the old disk connection BEFORE `Self::recreate`
            // unlinks/replaces `&self.file`, so old and new inodes are never
            // open together and any recreate/fence error leaves `self` cleanly
            // retired with no open file fd.
            InstancePolicy::retire(&self.policy, "sql cache domain change");
            if let Err(err) = self.prepare_close_without_checkpoint() {
                self.clear_checkpoint_failed();
                return Err(err);
            }
            drop(std::mem::replace(
                &mut self.conn,
                Connection::open_in_memory()?,
            ));
            self.verify_file_op_still_valid("sql cache domain recreate")?;
            let mut path_state = ReopenPathState::Unchanged;
            match Self::recreate_tracked(
                &self.file,
                self.memory_limit,
                self.max_threads,
                &mut path_state,
            ) {
                Ok(next) => self.replace_instance(next)?,
                Err(err) => {
                    self.apply_reopen_path_state(path_state);
                    return Err(err);
                }
            }
            pin = None;
        }

        // The cache as its own manifest: latest live revisions, aliases, base
        // revisions, rooted rows, link target indexes, and committed body keys,
        // held in memory between appends (module docs § Delta grain). Taken out
        // of the store for this sync and put back only on a clean no-op or once
        // its append has committed.
        let manifest_span = timing::op::phase("sql.sync.manifest");
        let mut manifest = self.take_manifest(pin.as_ref())?;
        manifest_span.stop();

        // Other roots' contents move no ambient fingerprint (§ Rooted rows),
        // so this runs BEFORE the no-op check, from the in-memory rooted index.
        let (rooted, checked_witnesses) = if pin.is_some() {
            manifest.rooted.affected(docs, corpus, mounts)
        } else {
            (BTreeSet::new(), Vec::new())
        };
        if let Some(p) = &pin {
            // THREE witnesses, one no-op check: base motion (`base-projection.md`
            // §7) and rooted-row motion append even when the fingerprint did
            // not move, so a pinned fingerprint alone does not prove the file
            // is current.
            if p.fingerprint == fingerprint
                && p.base_fold.as_deref() == base_fold
                && rooted.is_empty()
            {
                manifest.rooted.record_witnesses(checked_witnesses);
                self.manifest = Some(manifest);
                return Ok(None);
            }
        }

        let (added, changed, removed, base_delta) = {
            let ds_span = timing::op::phase("sql.sync.doc_state");
            let doc_state = manifest.ensure_doc_state(&self.conn)?;
            ds_span.stop();
            let (added, changed, removed) =
                Self::diff_revisions(pin.as_ref(), &doc_state.revs, docs, fingerprint);
            let base_delta = Self::base_delta(pin.as_ref(), &doc_state.base_revs, base);
            (added, changed, removed, base_delta)
        };

        // Unchanged docs whose link resolution the delta can move — on either
        // plane. A base member appearing, vanishing, or shifting a tie-break
        // moves what `exclusion`/`exclusion_path` say in docs that did not
        // move (§7).
        let affected = if pin.is_none() {
            BTreeSet::new()
        } else {
            let mut affected =
                self.resolution_affected(&mut manifest, docs, &added, &changed, &removed)?;
            affected.extend(self.base_affected(&mut manifest, docs, &base_delta)?);
            affected.extend(rooted);
            affected.retain(|p| !added.contains(p.as_str()) && !changed.contains(p.as_str()));
            affected
        };

        let counts = AppendCounts {
            generation: pin.as_ref().map_or(0, |p| p.generation) + 1,
            added: u64_len(added.len()),
            changed: u64_len(changed.len() + affected.len()),
            removed: u64_len(removed.len()),
        };

        // Stage the re-projection set with the FULL corpus index (link
        // resolution is corpus-global even when the projected set is not).
        let mut reproject: BTreeSet<String> = added.iter().map(|p| (*p).to_owned()).collect();
        reproject.extend(changed.iter().map(|p| (*p).to_owned()));
        reproject.extend(affected.iter().cloned());
        if !reproject.is_empty() {
            let bk_span = timing::op::phase("sql.sync.body_keys");
            manifest.ensure_body_keys(&self.conn)?;
            bk_span.stop();
        }
        let prev_max_rg_bytes = self.body_text_rg.max_rg_bytes;
        self.uncheckpointed = true;
        self.checkpoint_failed = false;
        let app_span = timing::op::phase("sql.sync.append");
        let body_text_rg = self.append_batched(
            AppendPlan {
                docs,
                reproject: &reproject,
                index: docs.index(),
                corpus,
                mounts,
                exclusion,
                base,
                base_delta: &base_delta,
                removed: &removed,
                counts,
                fingerprint,
                base_fold,
                sampled_utc_ms,
            },
            &mut manifest,
        )?;
        app_span.stop();
        // If `DuckDB` auto-checkpointed during `COMMIT` and truncated the WAL,
        // reflect the clean state rather than leaving `uncheckpointed` sticky.
        self.uncheckpointed = wal_nonempty(&self.file);
        self.body_text_rg = body_text_rg;
        if self.body_text_rg_state != BodyTextRgState::TransientFallback {
            self.body_text_rg_state = BodyTextRgState::Persisted;
        }
        let doc_state = manifest.ensure_doc_state(&self.conn)?;
        Self::update_doc_manifest_after_append(
            doc_state,
            docs,
            &reproject,
            &removed,
            base,
            &base_delta,
            counts.generation,
        );
        manifest.remove_docs(&removed);
        manifest.rooted.refresh_all_witnesses(corpus, mounts);
        manifest.generation = counts.generation;
        self.manifest = Some(manifest);
        self.tighten_threads_if_needed(prev_max_rg_bytes)?;
        if counts.generation == 1 && self.policy.check().is_ok() {
            self.try_cluster_frontmatter_best_effort()?;
            self.policy.check()?;
        }
        Ok(Some(counts))
    }

    fn update_doc_manifest_after_append(
        doc_state: &mut manifest::DocManifest,
        docs: &dyn model::catalog::DocumentCatalog,
        reproject: &BTreeSet<String>,
        removed: &[String],
        base: Option<&BaseWalk<'_>>,
        base_delta: &BaseDelta,
        generation: i64,
    ) {
        for path in reproject {
            if let Some(revision) = docs.revision(path) {
                doc_state.revs.insert(path.clone(), revision.0.clone());
            }
            doc_state.latest_gen.insert(path.clone(), generation);
        }
        for path in removed {
            doc_state.latest_gen.insert(path.clone(), generation);
        }
        if let Some(walk) = base {
            for (member, live_rev) in &base_delta.reproject {
                let path = walk.members[*member].path.clone();
                doc_state.base_revs.insert(path.clone(), live_rev.clone());
                doc_state.base_latest_gen.insert(path, generation);
            }
        }
        for path in &base_delta.removed {
            doc_state.base_revs.remove(path);
            doc_state.base_latest_gen.insert(path.clone(), generation);
        }
    }

    /// Diff `docs` against the manifest's pinned `(path -> file_rev)` map.
    /// When `docs` carries a generation delta from `pin.fingerprint`, checks
    /// only those candidate paths in O(|candidates|); otherwise falls back to
    /// diffing `docs.revisions()`.
    fn diff_revisions<'a>(
        pin: Option<&Pin>,
        manifest_revs: &std::collections::HashMap<String, String>,
        docs: &'a dyn model::catalog::DocumentCatalog,
        fingerprint: &str,
    ) -> (BTreeSet<&'a str>, BTreeSet<&'a str>, Vec<String>) {
        let mut added: BTreeSet<&'a str> = BTreeSet::new();
        let mut changed: BTreeSet<&'a str> = BTreeSet::new();
        let delta_candidates = pin
            .filter(|_| docs.fingerprint() == Some(fingerprint))
            .and_then(|p| docs.changed_paths_since(&p.fingerprint));

        if let Some(candidates) = delta_candidates {
            let mut seen: HashSet<&str> = HashSet::with_capacity(candidates.len());
            let mut removed: Vec<String> = Vec::new();
            for path in candidates {
                if !seen.insert(path) {
                    continue;
                }
                match (docs.revision(path), manifest_revs.get(path)) {
                    (Some(_), None) => {
                        added.insert(path);
                    }
                    (Some(live), Some(stored)) => {
                        if *stored != live.0 {
                            changed.insert(path);
                        }
                    }
                    (None, Some(_)) => {
                        removed.push(path.to_owned());
                    }
                    (None, None) => {}
                }
            }
            removed.sort_unstable();
            return (added, changed, removed);
        }

        let mut matched = 0usize;
        for (path, revision) in docs.revisions() {
            match manifest_revs.get(path) {
                None => {
                    added.insert(path);
                }
                Some(rev) => {
                    matched += 1;
                    if *rev != revision.0 {
                        changed.insert(path);
                    }
                }
            }
        }
        // Every manifest path met a live member: nothing was removed.
        let removed = if matched == manifest_revs.len() {
            Vec::new()
        } else {
            let mut rem: Vec<String> = manifest_revs
                .keys()
                .filter(|p| docs.revision(p).is_none())
                .cloned()
                .collect();
            rem.sort_unstable();
            rem
        };
        (added, changed, removed)
    }

    /// The manifest at the file's pin `pin`: the one this store holds when
    /// it is at that generation, empty for a cold generation 0, else loaded
    /// minimally from the file (rooted rows first; other indexes lazily).
    fn take_manifest(&mut self, pin: Option<&Pin>) -> Result<Box<Manifest>, ViewError> {
        let Some(pin) = pin else {
            return Ok(Box::new(Manifest::empty_cold()));
        };
        if let Some(held) = self.manifest.take()
            && held.generation == pin.generation
        {
            return Ok(held);
        }
        Ok(Box::new(Manifest::load_for_pin(
            &self.conn,
            pin.generation,
        )?))
    }

    /// Write every bounded batch under one generation transaction. The plan
    /// is decided against the committed cache before this method begins.
    ///
    /// Mutates `manifest` in place per flushed batch; on any error or rollback
    /// the caller drops `manifest`, leaving `self.manifest = None`.
    #[allow(clippy::too_many_lines)]
    fn append_batched(
        &mut self,
        plan: AppendPlan<'_>,
        manifest: &mut Manifest,
    ) -> Result<BodyTextRg, ViewError> {
        // Restore only the writer's required settings here. Other caller
        // settings retain the existing completion-time best-effort restore.
        // There is no exclusion with an executing query: later caller SETs
        // can temporarily change this policy during the append.
        self.policy.check()?;
        let _file_op = self.begin_file_op("sql cache append")?;
        let required: Vec<_> = self
            .baseline
            .iter()
            .filter(|(name, _)| required_writer_setting(name))
            .cloned()
            .collect();
        InstancePolicy::restore(&self.policy, &self.conn, &required)?;

        let mut body_text_txn = BodyTextTxn::new(self.body_text_rg);
        if let Err(err) = self.conn.execute_batch("BEGIN") {
            if is_invalidated_error(&err) {
                self.retire_invalidated("sql cache invalidated at append begin");
            }
            return Err(err.into());
        }
        let appended = (|| {
            let generation = Value::BigInt(plan.counts.generation);
            let mut rows = Rows::default();
            let mut seen = [0usize; 14];
            let mut staged_bytes = 0usize;
            let mut flush = |rows: &mut Rows, manifest: &mut Manifest| -> Result<(), ViewError> {
                self.policy.check()?;
                self.fencer
                    .check_not_fenced_or_detached("sql cache append")?;
                if !self.file_identity_matches_disk() {
                    return Err(policy_error(
                        "sql cache append: sql cache file unlinked or replaced on disk",
                    ));
                }
                if rows.doc.is_empty() && rows.base.is_empty() {
                    return Ok(());
                }
                fill_exclusions(rows, plan.exclusion);
                #[cfg(test)]
                note_staged_body_bytes(rows);
                self.append_batch_rows(
                    rows,
                    &generation,
                    manifest.body_keys.as_mut(),
                    &mut body_text_txn,
                )?;
                manifest.record_flushed_batch(rows);
                #[cfg(test)]
                FLUSHED_BATCHES.with(|n| n.set(n.get() + 1));
                *rows = Rows::default();
                Ok(())
            };

            for path in plan.reproject {
                let aliases = with_document(plan.docs, path, |doc| {
                    collect_doc(path, doc, plan.index, &mut rows, plan.corpus, plan.mounts);
                    model::doc_aliases(doc)
                })?;
                manifest.set_doc_aliases(path, aliases);
                // The lease ends inside with_document. Projected rows own
                // their payload before flushing or admitting the next member.
                staged_bytes = staged_bytes.saturating_add(newly_staged_bytes(&rows, &mut seen));
                if staged_bytes >= STAGED_BATCH_BYTES || flush_each_member() {
                    flush(&mut rows, manifest)?;
                    staged_bytes = 0;
                    seen.fill(0);
                }
            }
            // `.base` members stay borrowed from the caller's walk rather
            // than cloned into the delta before batching.
            if let Some(walk) = plan.base {
                for &(member, _) in &plan.base_delta.reproject {
                    crate::collect_base(std::slice::from_ref(&walk.members[member]), &mut rows);
                    staged_bytes =
                        staged_bytes.saturating_add(newly_staged_bytes(&rows, &mut seen));
                    if staged_bytes >= STAGED_BATCH_BYTES {
                        flush(&mut rows, manifest)?;
                        staged_bytes = 0;
                        seen.fill(0);
                    }
                }
            }
            flush(&mut rows, manifest)?;
            self.policy.check()?;
            let doc_state = manifest
                .doc_state
                .as_ref()
                .expect("ensure_doc_state ran before append_batched");
            let final_rg = body_text_txn.finish();
            self.append_tail(&plan, doc_state, final_rg)?;
            self.policy.check()?;
            Ok(final_rg)
        })();
        let final_rg = match appended {
            Ok(rg) => {
                if let Err(err) = self
                    .verify_file_op_still_valid("sql cache append commit")
                    .and_then(|()| self.policy.check())
                {
                    self.rollback_or_retire("sql cache append rollback failed");
                    return Err(err);
                }
                if let Err(err) = self.conn.execute_batch("COMMIT") {
                    // A failed `COMMIT` (e.g. `DuckDB` autocheckpoint OOM after
                    // writing the transaction durably to the WAL) can still
                    // leave `plan.counts.generation` in the intact WAL that
                    // `retire_invalidated` preserves for reopen. Advance
                    // `committed_gen` and `commit_epoch` conservatively so
                    // callers advance `synced_seq` even when recovery is
                    // deferred (e.g. an active read holds `self.policy`),
                    // preventing an older snapshot caller from rolling the
                    // recovered WAL backward.
                    if plan.counts.generation > 0 {
                        self.committed_gen = self.committed_gen.max(plan.counts.generation);
                        self.commit_epoch = self.commit_epoch.wrapping_add(1);
                    }
                    self.rollback_or_retire("sql cache append commit rollback failed");
                    self.retire_invalidated("sql cache append commit failed");
                    return Err(err.into());
                }
                self.committed_gen = self.committed_gen.max(plan.counts.generation);
                self.commit_epoch = self.commit_epoch.wrapping_add(1);
                rg
            }
            Err(e) => {
                self.rollback_or_retire("sql cache append rollback failed");
                if is_invalidated_view_error(&e) {
                    self.retire_invalidated("sql cache invalidated during append");
                }
                return Err(e);
            }
        };
        Ok(final_rg)
    }

    /// Lower `threads`, activate the bloated-cache read gate, warn when
    /// per-thread headroom exceeds `memory_limit`, and patch ONLY `threads` /
    /// `worker_threads` in the steady and any active raised restore baselines
    /// so a concurrent caller's GLOBAL `SET` cannot leak into the baseline.
    fn tighten_threads_if_needed(&mut self, prev_max_rg_bytes: u64) -> Result<(), ViewError> {
        let max_rg = self.body_text_rg.max_rg_bytes;
        if should_serialize_reads(self.memory_limit, max_rg) {
            self.policy.set_read_limit(Some(1));
        }
        if sql_thread_memory_for(max_rg) > sql_thread_memory_for(prev_max_rg_bytes) {
            warn_if_headroom_exceeds_limit(&self.file, self.memory_limit, max_rg);
        }
        let target = self.target_threads(max_rg);
        if target >= self.threads {
            return Ok(());
        }
        let mut raised = self
            .policy
            .raised
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.conn.execute_batch(&format!(
            "SET threads={target}; SET async_threads={target};"
        ))?;
        let mut stmt = self.conn.prepare(
            "SELECT name, value FROM duckdb_settings() \
             WHERE name IN ('threads', 'worker_threads', 'async_threads')",
        )?;
        let mut thread_vals: Vec<(String, String)> = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            thread_vals.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        }
        let patch = |base: &Settings| -> Arc<Settings> {
            Arc::new(
                base.iter()
                    .map(|(name, was)| {
                        if let Some((_, now)) = thread_vals.iter().find(|(seen, _)| seen == name) {
                            (name.clone(), now.clone())
                        } else {
                            (name.clone(), was.clone())
                        }
                    })
                    .collect(),
            )
        };
        let mut steady = self
            .policy
            .baseline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let updated = patch(&steady);
        *steady = Arc::clone(&updated);
        self.baseline = updated;
        if let Some(current_raised) = raised.as_ref() {
            *raised = Some(patch(current_raised));
        }
        drop(steady);
        drop(raised);
        self.threads = target;
        Ok(())
    }

    /// The base plane's delta against the in-memory base manifest
    /// (`base-projection.md` §7): the latest `base(path, file_rev)` map diffed
    /// against the live walk, exactly as `doc(path, file_rev)` is diffed
    /// against the live parsed corpus.
    ///
    /// A member with a NULL `file_rev` (unreadable, §4.4) compares unequal to
    /// everything, so it re-reads at every sync until it heals — deliberate,
    /// and the reason `file_rev` is `Option` here rather than a sentinel
    /// string that could accidentally match.
    ///
    /// Handed no walk, the base plane is NOT ASKED: nothing is re-projected and
    /// nothing is tombstoned. An absent walk must never read as an empty one,
    /// or the next append would tombstone every member the workspace still has.
    fn base_delta(
        pin: Option<&Pin>,
        manifest: &BTreeMap<String, Option<String>>,
        base: Option<&BaseWalk<'_>>,
    ) -> BaseDelta {
        let Some(base) = base else {
            return BaseDelta::default();
        };
        if pin.is_some_and(|p| p.base_fold.as_deref() == Some(base.fold))
            && manifest.len() == base.members.len()
            && !manifest.values().any(Option::is_none)
            && !base.members.iter().any(|m| m.bytes.is_err())
        {
            return BaseDelta::default();
        }

        let mut delta = BaseDelta::default();
        for (index, member) in base.members.iter().enumerate() {
            let live_rev = member
                .bytes
                .as_ref()
                .ok()
                .map(|raw| crate::hex16(&model::leaf_digest(raw)));
            let moved = match manifest.get(&member.path) {
                None => true,
                // NULL on either side never compares equal: an unreadable
                // member re-reads until it heals.
                Some(pinned) => match (pinned, &live_rev) {
                    (Some(pinned), Some(live)) => pinned != live,
                    _ => true,
                },
            };
            if moved {
                delta.moved_keys.insert(member.path.clone());
                delta.reproject.push((index, live_rev));
            }
        }
        let live: BTreeSet<&str> = base.members.iter().map(|m| m.path.as_str()).collect();
        for path in manifest.keys() {
            if !live.contains(path.as_str()) {
                delta.moved_keys.insert(path.clone());
                delta.removed.push(path.clone());
            }
        }
        delta
    }

    /// Docs whose `exclusion` / `exclusion_path` the base delta can move
    /// (`base-projection.md` §7) — over ALL link rows, not the dangling ones.
    ///
    /// Looked up through the in-memory case-exact base-link inverted index
    /// (loaded once lazily when a `.base` member moves and updated per batch
    /// thereafter).
    fn base_affected(
        &self,
        manifest: &mut Manifest,
        docs: &dyn model::catalog::DocumentCatalog,
        delta: &BaseDelta,
    ) -> Result<BTreeSet<String>, ViewError> {
        if delta.moved_keys.is_empty() {
            return Ok(BTreeSet::new());
        }
        // Each moved member contributes both of its name-keys, case-exact.
        let mut keys: BTreeSet<&str> = BTreeSet::new();
        for path in &delta.moved_keys {
            keys.insert(path.as_str());
            if let Some(stem) = path.rsplit('/').next() {
                keys.insert(stem);
            }
        }

        let index = manifest.ensure_base_link_index(&self.conn)?;
        let mut affected = BTreeSet::new();
        index.lookup(keys.iter().copied(), |src| {
            if !affected.contains(src) && docs.revision(src).is_some() {
                affected.insert(src.to_owned());
            }
        });
        Ok(affected)
    }

    /// Unchanged docs holding a link whose target names a moved name: the
    /// name keys of added/removed paths (stem + full key) plus the aliases
    /// entering or leaving through added/changed/removed docs, matched
    /// against the in-memory inverted index over `link`, `frontmatter_link`,
    /// and `lock` (module docs § Delta grain — a superset of the resolver's
    /// keys, never a subset).
    ///
    /// For a `changed` doc whose path stayed present, only aliases in the
    /// symmetric difference `old_aliases △ new_aliases` enter `names`: an edit
    /// that leaves a page's aliases unchanged leaves `CorpusIndex` identical.
    fn resolution_affected(
        &self,
        manifest: &mut Manifest,
        docs: &dyn model::catalog::DocumentCatalog,
        added: &BTreeSet<&str>,
        changed: &BTreeSet<&str>,
        removed: &[String],
    ) -> Result<BTreeSet<String>, ViewError> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        for path in added
            .iter()
            .copied()
            .chain(removed.iter().map(String::as_str))
        {
            let key = path.trim_end_matches(".md").to_lowercase();
            if let Some(stem) = key.rsplit('/').next() {
                names.insert(stem.to_owned());
            }
            names.insert(key);
        }
        let doc_aliases_map = manifest.doc_state.as_ref().map(|d| &d.aliases);
        // Added docs contribute all their aliases.
        for path in added {
            names.extend(with_document(docs, path, model::doc_aliases)?);
        }
        // Removed docs contribute their previous aliases from the in-memory
        // manifest (no SQL scan).
        if let Some(aliases_map) = doc_aliases_map {
            for path in removed {
                if let Some(old) = aliases_map.get(path.as_str()) {
                    names.extend(old.iter().cloned());
                }
            }
        }
        // Changed docs keep the same path; only aliases that entered or left
        // can move another document's link resolution.
        for path in changed {
            let new_aliases: BTreeSet<String> = with_document(docs, path, model::doc_aliases)?
                .into_iter()
                .collect();
            let old_aliases = doc_aliases_map.and_then(|m| m.get(*path));
            match old_aliases {
                Some(old) => {
                    for alias in old.symmetric_difference(&new_aliases) {
                        names.insert(alias.clone());
                    }
                }
                None => {
                    names.extend(new_aliases);
                }
            }
        }
        if names.is_empty() {
            return Ok(BTreeSet::new());
        }

        let removed_set: HashSet<&str> = removed.iter().map(String::as_str).collect();
        let index = manifest.ensure_link_index(&self.conn)?;
        let mut affected = BTreeSet::new();
        index.lookup(names.iter().map(String::as_str), |src| {
            if !added.contains(src)
                && !changed.contains(src)
                && !removed_set.contains(src)
                && !affected.contains(src)
                && docs.revision(src).is_some()
            {
                affected.insert(src.to_owned());
            }
        });
        Ok(affected)
    }

    /// Append one bounded batch of live rows. Every appender is flushed and
    /// dropped before the next batch; the caller owns the one transaction.
    fn append_batch_rows(
        &self,
        rows: &Rows,
        generation: &Value,
        body_keys: Option<&mut BodyKeySet>,
        body_text_txn: &mut BodyTextTxn,
    ) -> Result<(), ViewError> {
        // doc: path, generation, tombstone, rest.
        if !rows.doc.is_empty() {
            let mut app = self.conn.appender_to_db("doc", "hist")?;
            for row in &rows.doc {
                let mut r: Vec<Value> = Vec::with_capacity(row.len() + 2);
                r.push(row[0].clone());
                r.push((*generation).clone());
                r.push(Value::Boolean(false));
                r.extend(row[1..].iter().cloned());
                app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            }
            app.flush()?;
        }

        self.append_scalar(&rows.frontmatter, "frontmatter", generation)?;
        if !rows.link.is_empty() {
            crate::append_listed(
                &self.conn,
                "hist",
                "link",
                crate::LINK_SCALAR_COLS,
                Some(generation),
                &rows.link,
            )?;
        }
        if !rows.frontmatter_link.is_empty() {
            crate::append_listed(
                &self.conn,
                "hist",
                "frontmatter_link",
                crate::FRONTMATTER_LINK_SCALAR_COLS,
                Some(generation),
                &rows.frontmatter_link,
            )?;
        }
        self.append_scalar(&rows.lock, "lock", generation)?;
        self.append_scalar(&rows.tag, "tag", generation)?;
        self.append_scalar(&rows.frontmatter_tag, "frontmatter_tag", generation)?;
        self.append_scalar(&rows.frontmatter_fault, "frontmatter_fault", generation)?;
        self.append_rendered(
            rows.section.len(),
            |i| rows.section_row(i),
            "section",
            generation,
        )?;
        self.append_rendered(rows.task.len(), |i| rows.task_row(i), "task", generation)?;
        if let Some(body_keys) = body_keys {
            self.append_body_chunks(rows, generation, body_keys, body_text_txn)?;
        }

        // base: path, generation, tombstone, rest — the hist.doc shape.
        if !rows.base.is_empty() {
            let mut app = self.conn.appender_to_db("base", "hist")?;
            for row in &rows.base {
                let mut r: Vec<Value> = Vec::with_capacity(row.len() + 2);
                r.push(row[0].clone());
                r.push((*generation).clone());
                r.push(Value::Boolean(false));
                r.extend(row[1..].iter().cloned());
                app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            }
            app.flush()?;
        }
        self.append_scalar(&rows.base_view, "base_view", generation)?;
        self.append_scalar(&rows.base_formula, "base_formula", generation)?;

        Ok(())
    }

    fn append_superseded_rows<'a>(
        &self,
        table: &str,
        paths: impl Iterator<Item = &'a str>,
        prev_gens: &std::collections::HashMap<String, i64>,
        generation: &Value,
    ) -> Result<(), ViewError> {
        if prev_gens.is_empty() {
            return Ok(());
        }
        let mut sup: Option<duckdb::Appender<'_>> = None;
        for path in paths {
            if let Some(&prev_gen) = prev_gens.get(path) {
                let app = match &mut sup {
                    Some(app) => app,
                    None => sup.insert(self.conn.appender_to_db(table, "hist")?),
                };
                let r = [
                    Value::Text(path.to_owned()),
                    Value::BigInt(prev_gen),
                    generation.clone(),
                ];
                app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            }
        }
        if let Some(mut app) = sup {
            app.flush()?;
        }
        Ok(())
    }

    /// Finish the same transaction after every live batch: tombstones,
    /// superseded ledger rows, then exactly one pin row last.
    fn append_tail(
        &self,
        plan: &AppendPlan<'_>,
        doc_state: &manifest::DocManifest,
        body_text_rg: BodyTextRg,
    ) -> Result<(), ViewError> {
        let generation = Value::BigInt(plan.counts.generation);
        if !plan.removed.is_empty() {
            let mut app = self.conn.appender_to_db("doc", "hist")?;
            for path in plan.removed {
                let r = [
                    Value::Text(path.clone()),
                    generation.clone(),
                    Value::Boolean(true),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ];
                app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            }
            app.flush()?;
        }
        if !plan.base_delta.removed.is_empty() {
            let mut app = self.conn.appender_to_db("base", "hist")?;
            for path in &plan.base_delta.removed {
                let r = [
                    Value::Text(path.clone()),
                    generation.clone(),
                    Value::Boolean(true),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ];
                app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            }
            app.flush()?;
        }

        self.append_superseded_rows(
            "doc_superseded",
            plan.reproject
                .iter()
                .map(String::as_str)
                .chain(plan.removed.iter().map(String::as_str)),
            &doc_state.latest_gen,
            &generation,
        )?;
        let reprojected_bases = plan.base.into_iter().flat_map(|walk| {
            plan.base_delta
                .reproject
                .iter()
                .map(|&(member, _)| walk.members[member].path.as_str())
        });
        self.append_superseded_rows(
            "base_superseded",
            reprojected_bases.chain(plan.base_delta.removed.iter().map(String::as_str)),
            &doc_state.base_latest_gen,
            &generation,
        )?;

        if plan.counts.generation == 1 {
            // Atomically replace the gen-0 schema sentinel with the first real pin.
            self.conn
                .execute("DELETE FROM hist.pin WHERE gen = 0", [])?;
        }
        self.conn.execute(
            "INSERT INTO hist.pin \
             (gen, fingerprint, applied_at, files_added, files_changed, files_removed, \
              engine_version, cache_schema_version, base_fold) \
             VALUES (?, ?, now(), ?, ?, ?, ?, ?, ?)",
            duckdb::params_from_iter(
                [
                    generation,
                    Value::Text(plan.fingerprint.to_owned()),
                    Value::BigInt(i64_len(plan.counts.added)),
                    Value::BigInt(i64_len(plan.counts.changed)),
                    Value::BigInt(i64_len(plan.counts.removed)),
                    Value::Text(env!("CARGO_PKG_VERSION").to_owned()),
                    Value::BigInt(CACHE_SCHEMA_VERSION),
                    plan.base_fold
                        .map_or(Value::Null, |f| Value::Text(f.to_owned())),
                ]
                .iter(),
            ),
        )?;
        if let Some(sampled_utc_ms) = plan.sampled_utc_ms {
            self.conn.execute(
                "INSERT OR REPLACE INTO hist.pin_meta (gen, sampled_utc_ms) VALUES (?, ?)",
                duckdb::params![plan.counts.generation, sampled_utc_ms],
            )?;
        }
        if self.body_text_rg_state != BodyTextRgState::TransientFallback {
            write_body_text_rg(&self.conn, plan.counts.generation, body_text_rg)?;
        }
        Ok(())
    }

    /// Appender load of the body split (`docs/body-projection.md` §4): each
    /// staged row `(path, seq, section_seq, hpath, text, span_start, span_end,
    /// node_rev)` becomes one narrow `hist.body` row carrying `body_key`
    /// (full-hex blake3 of the chunk bytes) in place of `text`, plus one
    /// `hist.body_text` row when the key is new to this file's history. The
    /// dedup check runs in O(1) per chunk against the store's in-memory set of
    /// committed 32-byte blake3 digests, avoiding any full scan of
    /// `hist.body_text`.
    fn append_body_chunks(
        &self,
        rows: &Rows,
        generation: &Value,
        keys: &mut BodyKeySet,
        body_text_txn: &mut BodyTextTxn,
    ) -> Result<(), ViewError> {
        if rows.body.is_empty() {
            return Ok(());
        }
        let mut narrow = self.conn.appender_to_db("body", "hist")?;
        let mut texts: Option<duckdb::Appender<'_>> = None;
        for i in 0..rows.body.len() {
            // The row as loaded: its `hpath` rendered for this append only.
            let row = rows.body_row(i);
            let Value::Text(text) = &row[BODY_COL_TEXT] else {
                unreachable!("body row text column is TEXT by construction");
            };
            let hash = blake3::hash(text.as_bytes());
            let digest = *hash.as_bytes();
            let key = hash.to_hex().to_string();
            let r = [
                row[0].clone(),     // path
                generation.clone(), // gen
                row[1].clone(),     // seq
                row[2].clone(),     // section_seq
                row[3].clone(),     // hpath
                row[5].clone(),     // span_start
                row[6].clone(),     // span_end
                row[7].clone(),     // node_rev
                Value::Text(key.clone()),
            ];
            narrow.append_row(duckdb::appender_params_from_iter(r.iter()))?;
            if keys.insert(digest) {
                let app = match &mut texts {
                    Some(app) => app,
                    None => texts.insert(self.conn.appender_to_db("body_text", "hist")?),
                };
                let text_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
                let t = [Value::Text(key), Value::Text(text.clone())];
                app.append_row(duckdb::appender_params_from_iter(t.iter()))?;
                body_text_txn.push(text_bytes);
            }
        }
        narrow.flush()?;
        if let Some(mut app) = texts {
            app.flush()?;
        }
        Ok(())
    }

    /// Appender load of `n` hist rows produced one at a time by `row`: first
    /// column, generation, rest. A row's rendered `hpath` lives only while it
    /// is appended.
    fn append_rendered(
        &self,
        n: usize,
        row: impl Fn(usize) -> Vec<Value>,
        table: &str,
        generation: &Value,
    ) -> Result<(), ViewError> {
        if n == 0 {
            return Ok(());
        }
        let mut app = self.conn.appender_to_db(table, "hist")?;
        for i in 0..n {
            let mut row = row(i);
            row.insert(1, generation.clone());
            app.append_row(duckdb::appender_params_from_iter(row.iter()))?;
        }
        app.flush()?;
        Ok(())
    }

    /// Appender load of one all-scalar hist table: first column, generation, rest.
    fn append_scalar(
        &self,
        rows: &[Vec<Value>],
        table: &str,
        generation: &Value,
    ) -> Result<(), ViewError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut app = self.conn.appender_to_db(table, "hist")?;
        for row in rows {
            let mut r: Vec<Value> = Vec::with_capacity(row.len() + 1);
            r.push(row[0].clone());
            r.push(generation.clone());
            r.extend(row[1..].iter().cloned());
            app.append_row(duckdb::appender_params_from_iter(r.iter()))?;
        }
        app.flush()?;
        Ok(())
    }

    /// Open a caller-owned read on this store's `DuckDB` instance: a fresh
    /// connection whose snapshot is already pinned, so the rows it will
    /// answer from are the ones visible AT THIS CALL.
    ///
    /// **This is the seam that un-serializes `sql`.** The returned [`SqlRead`]
    /// borrows nothing from the store — it owns its connection, it is `Send`,
    /// and running it needs no access to the base connection at all. A caller
    /// that holds the store's mutex may therefore `sync`, open a read here,
    /// and RELEASE THE MUTEX before running the query; the query then costs
    /// other callers nothing but `DuckDB`'s own MVCC.
    ///
    /// **Why the snapshot is taken here and not in [`SqlRead::run`].** It must
    /// be pinned while the caller still holds the store — otherwise a
    /// concurrent caller's append could commit between the release and the
    /// query, and the answer would carry rows NEWER than the `as_of`
    /// fingerprint the served body reports. Pinning it under the lock keeps
    /// the served answer exactly as fresh as it claims to be (§Q3 honest
    /// tense), while the expensive part — the query — runs outside it.
    ///
    /// **`BEGIN` ALONE DOES NOT PIN IT, which is measured, not assumed.**
    /// `DuckDB` starts the transaction at its first real statement, not at
    /// `BEGIN`, so a `BEGIN`-only read saw an append that landed after it
    /// (4 rows where 3 were pinned —
    /// `a_read_opened_before_an_append_does_not_see_that_append`, which failed
    /// exactly this way before the forcing read below existed). The
    /// `hist.pin` read is what makes the transaction real: it touches the
    /// persisted storage the caller's own query will read, so the version it
    /// resolves is the one the whole transaction keeps. It is one row off the
    /// smallest table in the file.
    ///
    /// # Errors
    /// The connection cannot be cloned, or `BEGIN` / the forcing read fails.
    fn begin_read(&self) -> Result<SqlRead, ViewError> {
        self.begin_read_for(None)
    }

    fn begin_read_for(&self, peer_pid: Option<u32>) -> Result<SqlRead, ViewError> {
        self.policy.check()?;
        Self::pin_read(self.conn.try_clone()?, &self.policy, peer_pid)
    }

    fn pin_read(
        conn: Connection,
        policy: &Arc<InstancePolicy>,
        peer_pid: Option<u32>,
    ) -> Result<SqlRead, ViewError> {
        // `try_clone` shares the attached database instance but does not
        // inherit this connection's current catalog.
        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}"))?;
        conn.execute_batch("BEGIN")?;
        // Not a health check and not a warm-up: this is the statement that
        // MAKES the snapshot. Removing it silently re-opens the freshness lie.
        let (pinned_gen, fingerprint) = conn.query_row(
            "SELECT gen, fingerprint FROM hist.pin ORDER BY gen DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let sampled_utc_ms = if pinned_gen > 0 {
            match conn.query_row(
                "SELECT sampled_utc_ms FROM hist.pin_meta WHERE gen = ?",
                [pinned_gen],
                |row| row.get::<_, i64>(0),
            ) {
                Ok(ms) => Some(ms),
                Err(duckdb::Error::QueryReturnedNoRows) => None,
                Err(err) => return Err(err.into()),
            }
        } else {
            None
        };
        let interrupt = conn.interrupt_handle();
        let read_id = policy.register_read(&interrupt, peer_pid);
        let read = SqlRead {
            conn: Some(conn),
            read_id,
            pinned_gen,
            fingerprint,
            sampled_utc_ms,
            policy: Arc::clone(policy),
            hold: None,
        };
        // If another thread retired the instance while we cloned/began, drop
        // the read right here rather than handing out a doomed handle.
        policy.check()?;
        Ok(read)
    }

    /// [`SqlStore::begin_read`] on a store its owner shares as `shared`, the
    /// handle this store was locked through: the read keeps that handle
    /// until it ends. An owner that closes a shared store once no handle but
    /// its own is left therefore never closes one a read is still open on,
    /// wherever the caller that opened the read drops its own handle
    /// (merkle-spec §6.4).
    ///
    /// # Errors
    /// As [`SqlStore::begin_read`].
    pub fn begin_held_read(&self, shared: &Arc<Mutex<SqlStore>>) -> Result<SqlRead, ViewError> {
        self.begin_held_read_for(shared, None)
    }

    /// [`SqlStore::begin_held_read`], recording the caller's Unix peer pid for
    /// retirement-wait diagnostics.
    ///
    /// # Errors
    /// As [`SqlStore::begin_read`].
    pub fn begin_held_read_for(
        &self,
        shared: &Arc<Mutex<SqlStore>>,
        peer_pid: Option<u32>,
    ) -> Result<SqlRead, ViewError> {
        let mut read = self.begin_read_for(peer_pid)?;
        read.hold = Some(Arc::clone(shared));
        Ok(read)
    }

    /// Run one caller query through the rollback lane, start to finish, on a
    /// connection of its own — [`SqlStore::begin_read`] then [`SqlRead::run`].
    ///
    /// The whole call holds `&self`, so this is the lane for callers that are
    /// not contending for the store (the `mrd` CLI, tests). The served daemon
    /// door splits the two halves across the store mutex instead; see
    /// [`SqlStore::begin_read`].
    ///
    /// # Errors
    /// A connection failure is a `ViewError`; the caller's own SQL failing is
    /// `Ok` with the error string in the result (their register, not ours) —
    /// including `DuckDB`'s MVCC transaction conflicts, verbatim. Failed config
    /// restoration of the writer policy is a `ViewError` and retires the instance.
    #[allow(clippy::type_complexity)]
    pub fn query(
        &self,
        sql: &str,
    ) -> Result<Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>, ViewError> {
        self.begin_read()?.run(sql)
    }

    /// The explicit rebuild verb (ruling OQ3), which doubles as the repair
    /// path: delete the file and open a fresh, initialised one. The next
    /// [`SqlStore::sync`] is the cold build. Rebuild-and-swap is the ONLY
    /// compaction — in-place vacuum would violate never-edit.
    ///
    /// # Errors
    /// As [`SqlStore::open`] — and a file HELD by another process (the
    /// resident daemon) refuses instead of unlinking under it: unlink would
    /// succeed on unix, forking the holder onto a dead inode while a new
    /// file grows beside it.
    pub fn rebuild(file: &Path) -> Result<SqlStore, ViewError> {
        if file.exists() {
            // Prove the file is unheld before deleting it.
            drop(Connection::open(file)?);
        }
        Self::recreate(file, None, None)
    }

    /// Begin a drain scope on this store's bloated-cache read gate: reads
    /// queued waiting for an execution permit exit immediately with
    /// [`ViewError::Busy`] instead of running sequentially behind the active
    /// read, while already-executing reads finish cleanly. Dropping the
    /// returned guard ends the drain scope.
    #[must_use]
    pub fn begin_read_drain(&self) -> ReadDrainGuard {
        ReadDrainGuard::new(Arc::clone(&self.policy.read_gate))
    }

    /// Wait up to `wait` for every read opened on this instance to end;
    /// `true` once none is open. A caller holding this store's mutex — under
    /// which reads begin — only ever sees the count fall meanwhile. When
    /// `wait` is non-zero, enters a [`ReadDrainGuard`] so reads queued behind
    /// a bloated-cache execution gate exit promptly and drain time tracks the
    /// executing read rather than the sum of the queue.
    #[must_use]
    pub fn wait_for_reads(&self, wait: Duration) -> bool {
        if Arc::strong_count(&self.policy) == 1 {
            return true;
        }
        if wait.is_zero() {
            return false;
        }
        let _drain = self.begin_read_drain();
        let deadline = Instant::now() + wait;
        while Arc::strong_count(&self.policy) != 1 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Swap in `built` — a complete cache file of this store's corpus whose
    /// writer has closed it — for this store's file, and reopen (module docs
    /// § History compaction). The rename is the swap: a read opened before it
    /// answered from the old file whole, a read opened after it answers from
    /// the new one whole.
    ///
    /// The old instance closes first, and no read may be open on it
    /// ([`SqlStore::wait_for_reads`]): `DuckDB` names its WAL by the file's
    /// path, so an instance still open when the new file takes that path
    /// would checkpoint into the old inode and unlink the new file's WAL when
    /// it closed. An older instance a read still holds after its handle was
    /// dropped is outside this count; merkle-spec §6.4 states what its close
    /// costs.
    ///
    /// # Errors
    /// [`ViewError::Busy`] while a read is open on this instance, or when
    /// `built` still has a WAL beside it; the store then serves its own file,
    /// untouched. [`ViewError::Busy`] too when closing this instance left its
    /// WAL, and a failed rename or reopen: the store is then retired, and the
    /// next sync reopens whatever file stands at its path — the old one, with
    /// that WAL, in all but a failed reopen.
    pub fn swap_in(&mut self, built: &Path) -> Result<(), ViewError> {
        let _file_op = self.begin_file_op("sql cache compaction swap")?;
        if wal_path(built).exists() {
            return Err(policy_error(format!(
                "the rebuilt cache {} has a WAL beside it; its writer has not closed it",
                built.display()
            )));
        }
        // Retired before the close, so a failure below leaves a store the
        // next sync reopens ([`SqlStore::recover_retired`]).
        self.detach_reader("a read on the sql cache is still open; the swap waits for it to end")?;
        InstancePolicy::retire(&self.policy, "history compaction swap");
        self.disable_checkpoint_if_unowned()?;
        drop(std::mem::replace(
            &mut self.conn,
            Connection::open_in_memory()?,
        ));
        self.verify_file_op_still_valid("sql cache compaction swap")?;
        // A checkpoint that fails on close is swallowed and leaves the WAL's
        // entries. `DuckDB` refuses them beside another file, and the reopen
        // would answer by recreating an empty cache.
        if std::fs::metadata(wal_path(&self.file)).is_ok_and(|wal| wal.len() > 0) {
            return Err(policy_error(format!(
                "closing {} left its WAL; the old file stays",
                self.file.display()
            )));
        }
        // Capture `built`'s inode BEFORE `rename` so a racing foreign file
        // placed at `&self.file` between `rename` and `open` is never adopted.
        let built_id = sql_file_identity(built);
        std::fs::rename(built, &self.file).map_err(ViewError::Io)?;
        let mut path_state = ReopenPathState::Created(built_id);
        match Self::open_limited_with_max_threads_tracked(
            &self.file,
            self.memory_limit,
            self.max_threads,
            &mut path_state,
        ) {
            Ok(next) => self.replace_instance(next),
            Err(err) => {
                // `rename` already installed `built` at `&self.file`; apply the
                // tracked path state (`Created` or any subsequent recreate
                // transition) while still owned so a subsequent `recover_retired`
                // recognizes the renamed file without adopting foreign inodes.
                self.apply_reopen_path_state(path_state);
                Err(err)
            }
        }
    }

    /// The cache file this store holds open.
    #[must_use]
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The `memory_limit` this store runs under, in bytes; `None` is
    /// `DuckDB`'s default ([`SqlStore::open_limited`]).
    #[must_use]
    pub fn memory_limit(&self) -> Option<u64> {
        self.memory_limit
    }

    /// Highest monotonic engine generation sequence recorded as synced into
    /// this store (`0` when no sequence has been recorded).
    #[must_use]
    pub fn synced_seq(&self) -> u64 {
        self.synced_seq
    }

    /// Record that the store has been synced to at least generation sequence `seq`.
    pub fn record_synced_seq(&mut self, seq: u64) {
        self.synced_seq = self.synced_seq.max(seq);
    }

    /// Highest committed `hist.pin` generation known in memory (`0` on an empty
    /// cache), updated atomically right after `COMMIT` without executing a
    /// `DuckDB` query.
    #[must_use]
    pub fn committed_gen(&self) -> i64 {
        self.committed_gen
    }

    /// Monotonic counter incremented on every committed append transaction in
    /// this `SqlStore` (preserved across in-place reopens).
    #[must_use]
    pub fn commit_epoch(&self) -> u64 {
        self.commit_epoch
    }

    /// Whether `hist.body_text_rg` has a measured value that has not yet been
    /// persisted for the current pin generation (true for pre-upgrade v18 files;
    /// false when already persisted or when running on a transient probe
    /// fallback that must never be persisted).
    #[must_use]
    pub fn needs_body_text_rg_persist(&self) -> bool {
        self.body_text_rg_state == BodyTextRgState::MeasuredUnpersisted
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_persisted_body_text_rg(&self) -> bool {
        self.body_text_rg_state == BodyTextRgState::Persisted
    }

    #[cfg(test)]
    pub(crate) fn set_sql_log_sink(&self, sink: Arc<Mutex<Vec<String>>>) {
        *self
            .policy
            .sql_log_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    fn retire_invalidated(&mut self, reason: &str) {
        let _ = self.prepare_close_without_checkpoint();
        InstancePolicy::retire(&self.policy, reason);
        self.snapshots
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source
            .take();
    }

    fn rollback_or_retire(&mut self, reason: &str) {
        if let Err(err) = self.conn.execute_batch("ROLLBACK")
            && !err.to_string().contains("no transaction is active")
        {
            self.retire_invalidated(reason);
        }
    }

    /// Flush the WAL into the database file explicitly so a caller (such as
    /// background compaction before closing its temporary file, or pre-quiesce
    /// handover preparation) can run checkpoint compression under its own
    /// escalation policy instead of relying on `Drop`'s unescalated implicit
    /// checkpoint.
    ///
    /// On `Err`, bundled `DuckDB` invalidates the `ATTACH`ed catalog
    /// (`storage_manager.cpp`: "Detach and reattach it before using it again"),
    /// so this method retires the instance and clears its snapshot source
    /// immediately; [`SqlStore::recover_retired`] closes the invalidated
    /// instance and reopens the file with its intact WAL.
    ///
    /// # Errors
    /// `DuckDB` checkpoint failure (including memory-limit refusals).
    pub fn checkpoint(&mut self) -> Result<(), ViewError> {
        self.policy.check()?;
        let _file_op = self.begin_file_op("sql cache checkpoint")?;
        if self.body_text_rg_state == BodyTextRgState::MeasuredUnpersisted {
            let pin = match self.raw_pin() {
                Ok(pin) => pin,
                Err(err) => {
                    if is_invalidated_view_error(&err) {
                        self.retire_invalidated("sql cache invalidated before checkpoint");
                    }
                    return Err(err);
                }
            };
            if let Some(pin) = pin {
                if let Err(err) = self.conn.execute_batch("BEGIN") {
                    if is_invalidated_error(&err) {
                        self.retire_invalidated("sql cache invalidated before checkpoint");
                    }
                    return Err(err.into());
                }
                if let Err(err) = write_body_text_rg(&self.conn, pin.generation, self.body_text_rg)
                {
                    self.rollback_or_retire("sql cache checkpoint rollback failed");
                    if is_invalidated_error(&err) {
                        self.retire_invalidated("sql cache invalidated during checkpoint");
                    }
                    return Err(err.into());
                }
                if let Err(err) = self
                    .verify_file_op_still_valid("sql cache checkpoint")
                    .and_then(|()| self.policy.check())
                {
                    self.rollback_or_retire("sql cache checkpoint rollback failed");
                    return Err(err);
                }
                if let Err(err) = self.conn.execute_batch("COMMIT") {
                    self.rollback_or_retire("sql cache checkpoint commit rollback failed");
                    self.retire_invalidated("sql cache checkpoint commit failed");
                    return Err(err.into());
                }
                self.body_text_rg_state = BodyTextRgState::Persisted;
                self.uncheckpointed = true;
            }
        }
        self.verify_file_op_still_valid("sql cache checkpoint")?;
        self.policy.check()?;
        if let Err(err) = self.conn.execute_batch("CHECKPOINT") {
            self.retire_invalidated("sql cache checkpoint failed");
            return Err(err.into());
        }
        self.uncheckpointed = wal_nonempty(&self.file);
        self.checkpoint_failed = false;
        Ok(())
    }

    /// Record that an explicit pre-handover [`SqlStore::checkpoint`] failed on
    /// this store, so handover close may drop it without running `DuckDB`'s
    /// implicit shutdown checkpoint and leave the intact WAL for the successor.
    pub fn mark_checkpoint_failed(&mut self) {
        self.checkpoint_failed = true;
    }

    /// Clear the `checkpoint_failed` marker (for example after
    /// `PRAGMA disable_checkpoint_on_shutdown` refused on a locked store, so a
    /// later pre-handover pass does not skip recovery or checkpointing).
    pub fn clear_checkpoint_failed(&mut self) {
        self.checkpoint_failed = false;
    }

    /// Whether an explicit pre-handover [`SqlStore::checkpoint`] failed on this
    /// store and handover close should drop it without checkpointing.
    #[must_use]
    pub fn checkpoint_failed(&self) -> bool {
        self.checkpoint_failed
    }

    /// Disable `DuckDB`'s implicit shutdown checkpoint immediately before
    /// dropping a dirty or checkpoint-failed store, leaving the intact WAL on
    /// disk for the next opener to replay.
    ///
    /// # Errors
    /// Returns the `DuckDB` error (and logs it unconditionally, including for
    /// retired stores such as one locked by `SET lock_configuration=true`) when
    /// `PRAGMA disable_checkpoint_on_shutdown` fails so callers do not drop the
    /// store into an unbounded implicit shutdown checkpoint under a critical
    /// section.
    pub fn prepare_close_without_checkpoint(&mut self) -> Result<(), ViewError> {
        if let Err(err) = self
            .conn
            .execute_batch("PRAGMA disable_checkpoint_on_shutdown")
        {
            timing::say!(
                "sql-cache: PRAGMA disable_checkpoint_on_shutdown failed on {} (retired={}): {err}",
                self.file.display(),
                self.is_retired(),
            );
            return Err(err.into());
        }
        Ok(())
    }

    /// Current size in bytes of the companion `.wal` file on disk (0 if absent).
    #[must_use]
    pub fn wal_bytes(&self) -> u64 {
        std::fs::metadata(wal_path(&self.file)).map_or(0, |m| m.len())
    }

    /// Whether this store is live and has neither uncheckpointed writes nor a
    /// non-empty WAL on disk, so dropping it will not trigger an unbounded
    /// implicit `DuckDB` checkpoint.
    #[must_use]
    pub fn is_clean_for_close(&self) -> bool {
        !self.is_retired()
            && !self.fencer.is_fenced()
            && !self.fencer.is_detached()
            && !self.uncheckpointed
            && !wal_nonempty(&self.file)
    }

    /// The steady `threads` count currently enforced on this store.
    #[must_use]
    pub fn threads(&self) -> u64 {
        self.threads
    }

    /// Uncompressed byte total of the largest physical 2,048-row group in
    /// `hist.body_text` observed so far by this store.
    #[must_use]
    pub fn max_body_rg_bytes(&self) -> u64 {
        self.body_text_rg.max_rg_bytes
    }

    /// Whether this store currently serializes statement execution because a
    /// finite `memory_limit` coexists with oversized `hist.body_text` row
    /// groups (merkle-spec §6.4).
    #[must_use]
    pub fn serializes_reads(&self) -> bool {
        self.policy.serializes_reads()
    }

    /// The rung: the raised `memory_limit` this instance's last escalated
    /// append succeeded under, in bytes; `None` while every append has fit
    /// the steady limit (merkle-spec §6.4, the SQL memory policy).
    #[must_use]
    pub fn rung(&self) -> Option<u64> {
        self.rung
    }

    /// Record the rung ([`SqlStore::rung`]): `Some(limit)` after an append
    /// succeeded under a raised limit, `None` after one fit the steady limit.
    pub fn set_rung(&mut self, rung: Option<u64>) {
        self.rung = rung;
    }

    /// Run this instance under a `memory_limit` of `limit` bytes while the
    /// returned guard lives: an append the steady limit refused, escalated
    /// under the caller's reservation `hold` (merkle-spec §6.4, the SQL
    /// memory policy). A read ending meanwhile restores toward the raised
    /// limit, not the steady one.
    ///
    /// The guard ends on every path, unwinding included: it puts the
    /// open-time configuration back and only then drops `hold`. When
    /// `DuckDB` cannot lower the limit (running reads hold the memory), the
    /// instance is retired and keeps `hold` until it closes, so the next
    /// sync reopens the file under the steady limit once those reads end.
    /// An instance the guarded work replaced (a recovery or a recreate)
    /// keeps `hold` while any read still holds it.
    ///
    /// # Errors
    /// The `SET` or the configuration snapshot failed; the limit is then
    /// put back and `hold` dropped before this returns.
    pub fn raise_memory_limit<H: Send + 'static>(
        &mut self,
        limit: u64,
        hold: H,
    ) -> Result<Raised<'_>, ViewError> {
        let policy = Arc::clone(&self.policy);
        let mut raised = policy
            .raised
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = global_config_snapshot(&self.conn)?;
        let guard = Raised {
            policy: Arc::downgrade(&self.policy),
            store: self,
            hold: Some(Box::new(hold)),
        };
        let set = guard
            .store
            .conn
            .execute_batch(&format!("SET memory_limit='{}KiB';", limit.div_ceil(1024)))
            .and_then(|()| global_config_snapshot(&guard.store.conn));
        let after = match set {
            Ok(after) => after,
            Err(error) => {
                // The guard's end takes this lock: release it first.
                drop(raised);
                drop(guard);
                return Err(error.into());
            }
        };
        // The settings the raise moved (`memory_limit` and what `DuckDB`
        // derives from it), over the engine's open-time values.
        let moved = guard
            .store
            .baseline
            .iter()
            .map(|(name, was)| {
                let then = before.iter().find(|(seen, _)| seen == name);
                let now = after.iter().find(|(seen, _)| seen == name);
                match (then, now) {
                    (Some((_, then)), Some((_, now))) if then != now => (name.clone(), now.clone()),
                    _ => (name.clone(), was.clone()),
                }
            })
            .collect();
        *raised = Some(Arc::new(moved));
        drop(raised);
        Ok(guard)
    }

    /// The drawer-derived spill directory this store's instance is pointed at
    /// (card sql-spill-config-lockout).
    #[must_use]
    pub fn spill_dir(&self) -> PathBuf {
        self.file
            .parent()
            .map_or_else(|| PathBuf::from("sql-spill"), |p| p.join("sql-spill"))
    }

    /// The base connection — appends, pin reads, tests.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// One caller's read on a [`SqlStore`]'s `DuckDB` instance: its own connection,
/// its snapshot already pinned by an open transaction, and the engine's config
/// baseline to put back when it is done.
///
/// It owns everything it needs, so it is `Send` and outlives the store guard
/// that made it — which is the whole point (see [`SqlStore::begin_read`]).
/// Dropping one without calling [`SqlRead::run`] leaves the transaction to be
/// closed by the connection's own drop.
pub struct SqlRead {
    conn: Option<Connection>,
    read_id: u64,
    pinned_gen: i64,
    fingerprint: String,
    sampled_utc_ms: Option<i64>,
    policy: Arc<InstancePolicy>,
    /// The shared store this read was opened on
    /// ([`SqlStore::begin_held_read`]); declared after `conn`, so the read's
    /// connection is gone before the handle is released.
    hold: Option<Arc<Mutex<SqlStore>>>,
}

impl Drop for SqlRead {
    fn drop(&mut self) {
        // Remove our `InterruptHandle` before closing `conn`, so no concurrent
        // `retire()` signals a closing connection and `conn` closes before
        // `policy`'s strong count drops to 1.
        self.policy.unregister_read(self.read_id);
        drop(self.conn.take());
    }
}

impl fmt::Debug for SqlRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlRead").finish_non_exhaustive()
    }
}

/// Outcome of [`SqlRead::run_until_with_pin`], carrying the generation pin that
/// actually answered (which may advance if an OOM-failed statement re-pinned
/// for its single serialized solo retry) alongside the SQL result.
#[derive(Debug)]
pub struct SqlRunOutcome {
    /// The ambient fingerprint of the generation that answered.
    pub fingerprint: String,
    /// UTC epoch milliseconds at which that generation was sampled, if recorded.
    pub sampled_utc_ms: Option<i64>,
    /// The caller's SQL rows/columns or verbatim `DuckDB` error string.
    #[allow(clippy::type_complexity)]
    pub result: Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>,
}

impl SqlRead {
    /// The ambient fingerprint visible inside this transaction.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// UTC epoch milliseconds at which the engine sampled the corpus for this
    /// pinned generation, when persisted in `hist.pin_meta`.
    #[must_use]
    pub fn sampled_utc_ms(&self) -> Option<i64> {
        self.sampled_utc_ms
    }

    /// Finish the rollback lane: `statement → collect → ROLLBACK → restore
    /// config`. The transaction was opened and PINNED by
    /// [`SqlStore::begin_read`] — see there for why `BEGIN` alone is not
    /// enough. One
    /// execution path for every caller (the NO-SANDBOX ruling, 2026-08-14): no
    /// SQL restrictions or configuration lock. Reads retain base concurrency
    /// with append, including multi-statement calls.
    ///
    /// The config restore is the last step; writer-policy failure retires the
    /// instance. A GLOBAL-scope `SET` writes the `DBConfig` this connection shares with
    /// every other caller of the root, which no `ROLLBACK` reaches (card
    /// `sql-set-config-cross-caller-starvation`). It runs whether the caller's
    /// statement succeeded or failed — a failed statement can still have moved
    /// config before it failed — and it restores toward the ENGINE's values
    /// recorded at open, never toward whatever a concurrent caller happens to
    /// have in force ([`SqlStore::baseline`]).
    ///
    /// **What overlapping reads do NOT get.** GLOBAL settings belong to the
    /// shared `DatabaseInstance`, not to a connection, so while two reads
    /// overlap each can see the other's `SET` and either one's restore can put
    /// the engine's value back under the other. A caller's `SET` still governs
    /// its own statement whenever that statement runs alone, and no caller's
    /// writer-policy value is accepted after failed restoration: failure retires
    /// the instance. Making a `SET` private to an overlapping caller is not
    /// something one instance can offer. An overlapping SET can change native
    /// flushing mid-append; entry validation and retirement prevent persistent
    /// drift from silently binding later appends.
    ///
    /// # Errors
    /// A connection failure is a `ViewError`; the caller's own SQL failing is
    /// `Ok` with the error string in the result (their register, not ours) —
    /// including `DuckDB`'s MVCC transaction conflicts, verbatim. Failed config
    /// restoration of the writer policy is a `ViewError` and retires the instance.
    #[allow(clippy::type_complexity)]
    pub fn run(
        mut self,
        sql: &str,
    ) -> Result<Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>, ViewError> {
        self.finish(sql, None)
    }

    /// [`SqlRead::run`] for a caller that can leave: while the statement
    /// runs, `gone` is asked every [`LEAVE_TICK`], and once it answers `true`
    /// (or the instance is retired) the statement is interrupted, so a read
    /// nobody will receive stops holding the instance's threads, memory and
    /// this read's handle on the store. The interrupted statement is the
    /// caller's own failure (`Ok` with `DuckDB`'s interrupt words) unless the
    /// instance retired; the rollback and config restore run on live
    /// instances as on every call.
    ///
    /// # Errors
    /// As [`SqlRead::run`].
    #[allow(clippy::type_complexity)]
    pub fn run_until(
        mut self,
        sql: &str,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>, ViewError> {
        self.finish(sql, Some(gone))
    }

    /// As [`SqlRead::run_until`], returning the final pinned generation's
    /// `fingerprint` and `sampled_utc_ms` beside the SQL result so callers
    /// always stamp honest-tense freshness even when a serialized OOM retry
    /// re-pinned a newer committed generation.
    ///
    /// # Errors
    /// As [`SqlRead::run`].
    pub fn run_until_with_pin(
        mut self,
        sql: &str,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<SqlRunOutcome, ViewError> {
        let result = self.finish(sql, Some(gone))?;
        Ok(SqlRunOutcome {
            fingerprint: self.fingerprint.clone(),
            sampled_utc_ms: self.sampled_utc_ms,
            result,
        })
    }

    fn repin_transaction(&mut self) -> Result<(), ViewError> {
        let conn = self
            .conn
            .as_ref()
            .expect("SqlRead connection stays open until drop");
        conn.execute_batch(&format!("USE {SQL_CACHE_CATALOG}; BEGIN"))?;
        let res = (|| -> Result<(i64, String, Option<i64>), duckdb::Error> {
            let (pinned_gen, fingerprint): (i64, String) = conn.query_row(
                "SELECT gen, fingerprint FROM hist.pin ORDER BY gen DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let sampled_utc_ms = if pinned_gen > 0 {
                match conn.query_row(
                    "SELECT sampled_utc_ms FROM hist.pin_meta WHERE gen = ?",
                    [pinned_gen],
                    |row| row.get::<_, i64>(0),
                ) {
                    Ok(ms) => Some(ms),
                    Err(duckdb::Error::QueryReturnedNoRows) => None,
                    Err(err) => return Err(err),
                }
            } else {
                None
            };
            Ok((pinned_gen, fingerprint, sampled_utc_ms))
        })();
        match res {
            Ok((pinned_gen, fingerprint, sampled_utc_ms)) => {
                self.pinned_gen = pinned_gen;
                self.fingerprint = fingerprint;
                self.sampled_utc_ms = sampled_utc_ms;
                Ok(())
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(err.into())
            }
        }
    }

    #[allow(clippy::type_complexity, clippy::too_many_lines)]
    fn finish(
        &mut self,
        sql: &str,
        gone: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Result<(Vec<ColMeta>, Vec<Vec<Json>>), String>, ViewError> {
        self.policy.check()?;
        let policy = Arc::clone(&self.policy);
        let qhash = query_hash(sql);
        policy.set_read_query(self.read_id, qhash.clone());
        let conn = self
            .conn
            .as_ref()
            .expect("SqlRead connection stays open until drop");
        let stop = || policy.is_retired() || gone.is_some_and(|g| g());
        let permit = match InstancePolicy::acquire_read_permit(&policy, &stop, || {
            plan_reads_body_text_via_clone(&policy, conn, sql, &stop)
        }) {
            Ok(permit) => Some(permit),
            Err(ReadGateAbort::Retired) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(policy.check().expect_err("retired policy always refuses"));
            }
            Err(ReadGateAbort::Draining) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(policy_error(
                    "sql cache is draining for compaction or close; retry",
                ));
            }
            Err(ReadGateAbort::Interrupted) => None,
        };
        let Some(permit) = permit else {
            // Caller left while queued on the read gate: close the pinned
            // transaction cleanly, log the failed SQL, and return interrupt.
            let rolled_back = conn.execute_batch("ROLLBACK");
            if policy.is_retired() {
                let _ = rolled_back;
                return Err(policy.check().expect_err("retired policy always refuses"));
            }
            let restored = InstancePolicy::restore_read_with_stop(&policy, conn, &stop, false);
            rolled_back?;
            restored?;
            policy.check()?;
            let err = "Interrupt Error: Interrupted!".to_owned();
            policy.log_failed_sql(self.read_id, &qhash, policy.active_reads(), false, &err);
            return Ok(Err(err));
        };

        let out = match gone {
            // `SqlRead::run` spawns no watcher thread on the normal path;
            // `InstancePolicy::retire` interrupts registered handles directly
            // and runs one weak-held ticker per retired instance.
            None => run_query_checked(conn, sql, &stop),
            Some(_) => run_query_until(conn, sql, &stop),
        };
        let first_concurrency = permit.concurrency_at_start.max(policy.active_reads());
        // Always roll back before releasing the permit so DuckDB drops
        // any query-local decompression buffers before the next queued
        // read starts.
        let rolled_back = conn.execute_batch("ROLLBACK");
        drop(permit);
        if policy.is_retired() {
            let _ = rolled_back;
            return Err(policy.check().expect_err("retired policy always refuses"));
        }

        // Single serialized solo retry on DuckDB OOM: acquire exclusive access
        // BEFORE running `restore_read` so concurrent readers release memory
        // first (avoiding a transient OOM inside `global_config_snapshot`).
        if let Err(first_err) = &out
            && is_memory_limit_message(first_err)
            && !stop()
        {
            rolled_back?;
            let exclusive_permit =
                match InstancePolicy::acquire_exclusive_read_permit(&policy, &stop) {
                    Ok(p) => p,
                    Err(ReadGateAbort::Retired) => {
                        return Err(policy.check().expect_err("retired policy always refuses"));
                    }
                    Err(ReadGateAbort::Draining) => {
                        return Err(policy_error(
                            "sql cache is draining for compaction or close; retry",
                        ));
                    }
                    Err(ReadGateAbort::Interrupted) => {
                        InstancePolicy::restore_read_with_stop(&policy, conn, &stop, false)?;
                        policy.check()?;
                        let err = "Interrupt Error: Interrupted!".to_owned();
                        policy.log_failed_sql(self.read_id, &qhash, first_concurrency, false, &err);
                        return Ok(Err(err));
                    }
                };
            // Restore global config while holding exclusive solo access.
            if let Err(err) = InstancePolicy::restore_read_with_stop(&policy, conn, &stop, true) {
                drop(exclusive_permit);
                return Err(err);
            }
            if let Err(err) = policy.check() {
                drop(exclusive_permit);
                return Err(err);
            }
            let retry_span = timing::op::phase("sql.oom_retry");
            if let Err(err) = self.repin_transaction() {
                drop(exclusive_permit);
                retry_span.stop_as("sql.oom_retry.err");
                return Err(err);
            }
            let conn = self
                .conn
                .as_ref()
                .expect("SqlRead connection stays open until drop");
            let retry_out = match gone {
                None => run_query_checked(conn, sql, &stop),
                Some(_) => run_query_until(conn, sql, &stop),
            };
            let retry_rb = conn.execute_batch("ROLLBACK");
            if policy.is_retired() {
                let _ = retry_rb;
                drop(exclusive_permit);
                retry_span.stop_as("sql.oom_retry.err");
                return Err(policy.check().expect_err("retired policy always refuses"));
            }
            let retry_restored = InstancePolicy::restore_read_with_stop(&policy, conn, &stop, true);
            drop(exclusive_permit);
            retry_rb?;
            retry_restored?;
            policy.check()?;
            match retry_out {
                Ok(rows) => {
                    retry_span.stop();
                    policy.log_oom_retry_succeeded(
                        self.read_id,
                        &qhash,
                        first_concurrency,
                        first_err,
                    );
                    return Ok(Ok(rows));
                }
                Err(retry_err) => {
                    retry_span.stop_as("sql.oom_retry.err");
                    policy.log_failed_sql(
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

        let restored = InstancePolicy::restore_read_with_stop(&policy, conn, &stop, false);
        rolled_back?;
        restored?;
        policy.check()?;
        if let Err(ref msg) = out {
            policy.log_failed_sql(self.read_id, &qhash, first_concurrency, false, msg);
        }
        Ok(out)
    }
}

/// A [`SqlStore`] running under a raised `memory_limit`
/// ([`SqlStore::raise_memory_limit`]); dropping it ends the raise.
pub struct Raised<'s> {
    store: &'s mut SqlStore,
    /// The raised instance's policy. Weak, so the guard is not counted as an
    /// outstanding read ([`SqlStore::recover_retired`]).
    policy: std::sync::Weak<InstancePolicy>,
    hold: Option<Box<dyn Send>>,
}

impl fmt::Debug for Raised<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Raised").finish_non_exhaustive()
    }
}

impl std::ops::Deref for Raised<'_> {
    type Target = SqlStore;

    fn deref(&self) -> &SqlStore {
        self.store
    }
}

impl std::ops::DerefMut for Raised<'_> {
    fn deref_mut(&mut self) -> &mut SqlStore {
        self.store
    }
}

impl Drop for Raised<'_> {
    fn drop(&mut self) {
        let hold = self.hold.take();
        let Some(policy) = self.policy.upgrade() else {
            // The raised instance is gone, and its limit with it.
            drop(hold);
            return;
        };
        if !Arc::ptr_eq(&policy, &self.store.policy) {
            // The guarded work replaced the instance; reads may still hold
            // the raised one, so the hold stays as long as it does.
            park(&policy, hold);
            return;
        }
        let mut raised = policy
            .raised
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *raised = None;
        let unrestored = restore_global_config(&self.store.conn, &self.store.baseline);
        let limit_kept = unrestored
            .iter()
            .any(|name| name == "memory_limit" || name == "<config snapshot unavailable>");
        let writer_unrestored: Vec<&str> = unrestored
            .iter()
            .filter(|name| required_writer_setting(name))
            .map(String::as_str)
            .collect();
        let retire_reason = if limit_kept && !writer_unrestored.is_empty() {
            Some(format!(
                "memory_limit stayed raised after escalation and writer settings unrestored: {}",
                writer_unrestored.join(", ")
            ))
        } else if limit_kept {
            Some("memory_limit stayed raised after escalation".to_owned())
        } else if !writer_unrestored.is_empty() {
            Some(format!(
                "writer settings unrestored after escalation: {}",
                writer_unrestored.join(", ")
            ))
        } else {
            None
        };
        drop(raised);
        if let Some(reason) = retire_reason {
            InstancePolicy::retire(&policy, reason);
        }
        if limit_kept {
            park(&policy, hold);
        } else {
            drop(hold);
        }
    }
}

fn park(policy: &InstancePolicy, hold: Option<Box<dyn Send>>) {
    if let Some(hold) = hold {
        policy
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(hold);
    }
}

/// The `<file>.wal` sibling `DuckDB` keeps beside a database file.
fn wal_path(file: &Path) -> PathBuf {
    let mut os = file.as_os_str().to_owned();
    os.push(".wal");
    PathBuf::from(os)
}

/// Whether `<file>.wal` exists on disk with at least one byte.
fn wal_nonempty(file: &Path) -> bool {
    std::fs::metadata(wal_path(file)).is_ok_and(|wal| wal.len() > 0)
}

/// The fingerprint's domain-rule version prefix (`b3b:` → `b3b`). A missing
/// separator yields the whole string, which then simply never matches a
/// prefixed one.
fn fingerprint_version(fingerprint: &str) -> &str {
    fingerprint.split(':').next().unwrap_or(fingerprint)
}

/// Is this `DuckDB` open error the inter-process file lock (receipt P4)?
/// A held lock must degrade down the caller's ladder, never delete the file —
/// except for the repair verb, which refuses instead of degrading
/// ([`crate::ViewError::is_held`], the one caller outside this module).
pub(crate) fn is_lock_error(e: &duckdb::Error) -> bool {
    e.to_string().contains("Conflicting lock")
}

/// Is this `DuckDB` error message its buffer manager refusing memory past the
/// instance's `memory_limit`? Two of its refusals name the block it could
/// not get ("failed to pin block of size", "could not allocate block of
/// size"; `standard_buffer_manager.cpp`, v1.5.4), the third the data it
/// could not allocate ("failed to allocate data of size", a manifest read on
/// an 82k-page store at 27 MiB and 30 threads; merkle-spec §6.4).
#[must_use]
pub fn is_memory_limit_message(text: &str) -> bool {
    text.contains("Out of Memory")
        || text.contains("failed to pin block of size")
        || text.contains("could not allocate block of size")
        || text.contains("failed to allocate data of size")
}

/// Is this `DuckDB` error its buffer manager refusing memory past the
/// instance's `memory_limit`?
pub(crate) fn is_memory_limit_error(e: &duckdb::Error) -> bool {
    is_memory_limit_message(&e.to_string())
}

/// Is this `DuckDB` error reporting that an `ATTACH`ed catalog was invalidated
/// by an earlier fatal error (such as a failed checkpoint or autocheckpoint)
/// and must be detached and reattached before reuse?
fn is_invalidated_message(text: &str) -> bool {
    text.contains("has been invalidated")
        || text.contains("Detach and reattach")
        || text.contains("FATAL Error")
}

/// Is this `DuckDB` error a normal non-invalidating refusal of `CHECKPOINT`
/// because another transaction is active on the database?
fn is_active_txn_checkpoint_error(e: &duckdb::Error) -> bool {
    e.to_string().contains("Cannot CHECKPOINT: there are other")
}

fn is_invalidated_error(e: &duckdb::Error) -> bool {
    is_invalidated_message(&e.to_string())
}

fn is_invalidated_view_error(e: &ViewError) -> bool {
    match e {
        ViewError::Duckdb(err) => is_invalidated_error(err),
        ViewError::Io(_) | ViewError::Busy(_) => false,
    }
}

/// Whether a `DuckDB` error indicates missing/incompatible schema objects or
/// on-disk file corruption (as opposed to transient spill IO errors like
/// `ENOSPC` or memory refusals), justifying delete-and-recreate repair on open.
fn is_corrupt_or_schema_error(e: &duckdb::Error) -> bool {
    let text = e.to_string();
    text.contains("Catalog Error")
        || text.contains("Binder Error")
        || text.contains("Serialization Error")
        || text.contains("corrupt")
        || text.contains("Corrupt")
        || text.contains("checksum")
        || text.contains("not a valid DuckDB database")
}

fn u64_len(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn i64_len(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// A friendly type name for an arrow result column (best effort). The card
/// sql-scalar-type-render families name themselves in `DuckDB`'s own words —
/// the `Debug` fallback survives only for shapes `DuckDB`'s arrow export
/// cannot produce.
fn arrow_type_name(dt: &duckdb::arrow::datatypes::DataType) -> String {
    use duckdb::arrow::datatypes::{DataType as D, TimeUnit as U};
    match dt {
        D::Boolean => "BOOLEAN".to_owned(),
        D::Int8 => "TINYINT".to_owned(),
        D::Int16 => "SMALLINT".to_owned(),
        D::Int32 => "INTEGER".to_owned(),
        D::Int64 => "BIGINT".to_owned(),
        D::UInt8 => "UTINYINT".to_owned(),
        D::UInt16 => "USMALLINT".to_owned(),
        D::UInt32 => "UINTEGER".to_owned(),
        D::UInt64 => "UBIGINT".to_owned(),
        D::Float32 => "FLOAT".to_owned(),
        D::Float64 => "DOUBLE".to_owned(),
        D::Utf8 | D::LargeUtf8 => "VARCHAR".to_owned(),
        D::Binary | D::LargeBinary => "BLOB".to_owned(),
        D::List(_) | D::LargeList(_) => "LIST".to_owned(),
        D::Timestamp(_, Some(_)) => "TIMESTAMP WITH TIME ZONE".to_owned(),
        D::Timestamp(U::Second, None) => "TIMESTAMP_S".to_owned(),
        D::Timestamp(U::Millisecond, None) => "TIMESTAMP_MS".to_owned(),
        D::Timestamp(U::Microsecond, None) => "TIMESTAMP".to_owned(),
        D::Timestamp(U::Nanosecond, None) => "TIMESTAMP_NS".to_owned(),
        D::Date32 => "DATE".to_owned(),
        D::Time64(_) => "TIME".to_owned(),
        D::Interval(_) => "INTERVAL".to_owned(),
        // HUGEINT crosses arrow as exactly Decimal128(38, 0).
        D::Decimal128(38, 0) => "HUGEINT".to_owned(),
        D::Decimal128(w, s) | D::Decimal256(w, s) => format!("DECIMAL({w},{s})"),
        D::Struct(_) => "STRUCT".to_owned(),
        D::Map(..) => "MAP".to_owned(),
        D::Dictionary(..) => "ENUM".to_owned(),
        D::Union(..) => "UNION".to_owned(),
        D::FixedSizeList(..) => "ARRAY".to_owned(),
        other => format!("{other:?}"),
    }
}

/// Render one result cell into JSON. Scalars are exact; the temporal,
/// decimal, and container families speak `DuckDB`'s own SQL text
/// ([`crate::sqltext`], card sql-scalar-type-render). `ValueRef` is
/// `#[non_exhaustive]`, so a variant newer than this match cannot fail the
/// build: it shows its `Debug` form, the one repr that survives, and only
/// for a family this match has not learned; list/array cells slice out their own
/// row's elements (F1) and stay JSON arrays for the face's ruled ` / ` join.
/// `tz_col` marks a `TIMESTAMP WITH TIME ZONE` column ([`run_query`] reads
/// it off the arrow schema): the value is UTC and renders with the `+00`
/// marker, exactly as this ICU-less engine's own `::VARCHAR` cast would.
fn value_ref_to_json(v: duckdb::types::ValueRef<'_>, tz_col: bool) -> Json {
    use duckdb::types::ValueRef;
    match v {
        ValueRef::Null => Json::Null,
        ValueRef::Boolean(b) => Json::Bool(b),
        ValueRef::TinyInt(n) => Json::from(i64::from(n)),
        ValueRef::SmallInt(n) => Json::from(i64::from(n)),
        ValueRef::Int(n) => Json::from(i64::from(n)),
        ValueRef::BigInt(n) => Json::from(n),
        ValueRef::HugeInt(n) => {
            i64::try_from(n).map_or_else(|_| Json::String(n.to_string()), Json::from)
        }
        ValueRef::UTinyInt(n) => Json::from(u64::from(n)),
        ValueRef::USmallInt(n) => Json::from(u64::from(n)),
        ValueRef::UInt(n) => Json::from(u64::from(n)),
        ValueRef::UBigInt(n) => Json::from(n),
        ValueRef::UHugeInt(n) => {
            u64::try_from(n).map_or_else(|_| Json::String(n.to_string()), Json::from)
        }
        ValueRef::Float(f) => json_f64(f64::from(f)),
        ValueRef::Double(f) => json_f64(f),
        ValueRef::Decimal(d) => Json::String(d.to_string()),
        ValueRef::Timestamp(unit, t) => Json::String(sqltext::timestamp_text(unit, t, tz_col)),
        ValueRef::Date32(d) => Json::String(sqltext::date_text(d)),
        ValueRef::Time64(unit, t) => Json::String(sqltext::time_text(unit, t)),
        ValueRef::Interval {
            months,
            days,
            nanos,
        } => Json::String(sqltext::interval_text(months, days, nanos)),
        ValueRef::Text(bytes) => Json::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) | ValueRef::Geometry(bytes) => Json::String(hex(bytes)),
        // A list cell's ValueRef carries the WHOLE column array + a row index;
        // converting per-cell would dump every row's values into every cell
        // (F1). The owned conversion slices out this row's elements — and the
        // enum/struct/map/union families ride the same owned lane.
        ValueRef::List(..)
        | ValueRef::Array(..)
        | ValueRef::Enum(..)
        | ValueRef::Struct(..)
        | ValueRef::Map(..)
        | ValueRef::Union(..) => duck_value_to_json(&Value::from(v)),
        other => Json::String(format!("{other:?}")),
    }
}

/// An owned duckdb value into JSON — list/array elements and union members
/// after the row slice. Scalars render in `DuckDB`'s RAW form (a nested
/// timestamptz has lost its column's tz flag, so it renders unmarked — the
/// one documented divergence); struct/map cells become their `DuckDB` text.
/// A variant newer than this match shows its `Debug` form, as in
/// [`value_ref_to_json`].
fn duck_value_to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Boolean(b) => Json::Bool(*b),
        Value::TinyInt(n) => Json::from(i64::from(*n)),
        Value::SmallInt(n) => Json::from(i64::from(*n)),
        Value::Int(n) => Json::from(i64::from(*n)),
        Value::BigInt(n) => Json::from(*n),
        Value::HugeInt(n) => {
            i64::try_from(*n).map_or_else(|_| Json::String(n.to_string()), Json::from)
        }
        Value::UTinyInt(n) => Json::from(u64::from(*n)),
        Value::USmallInt(n) => Json::from(u64::from(*n)),
        Value::UInt(n) => Json::from(u64::from(*n)),
        Value::UBigInt(n) => Json::from(*n),
        Value::UHugeInt(n) => {
            u64::try_from(*n).map_or_else(|_| Json::String(n.to_string()), Json::from)
        }
        Value::Float(f) => json_f64(f64::from(*f)),
        Value::Double(f) => json_f64(*f),
        Value::Decimal(d) => Json::String(d.to_string()),
        Value::Timestamp(unit, t) => Json::String(sqltext::timestamp_text(*unit, *t, false)),
        Value::Date32(d) => Json::String(sqltext::date_text(*d)),
        Value::Time64(unit, t) => Json::String(sqltext::time_text(*unit, *t)),
        Value::Interval {
            months,
            days,
            nanos,
        } => Json::String(sqltext::interval_text(*months, *days, *nanos)),
        Value::Text(s) | Value::Enum(s) => Json::String(s.clone()),
        Value::Blob(bytes) | Value::Geometry(bytes) => Json::String(hex(bytes)),
        Value::List(items) | Value::Array(items) => {
            Json::Array(items.iter().map(duck_value_to_json).collect())
        }
        Value::Struct(_) | Value::Map(_) => Json::String(sqltext::raw_text(v)),
        Value::Union(member) => duck_value_to_json(member),
        other => Json::String(format!("{other:?}")),
    }
}

/// A finite `f64` as a JSON number; NaN/±Inf render as `null`.
fn json_f64(f: f64) -> Json {
    serde_json::Number::from_f64(f).map_or(Json::Null, Json::Number)
}

/// Lowercase hex of a byte slice (BLOB rendering).
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use model::RootedCorpus;

    /// Parse a fixture corpus.
    pub(crate) fn corpus(files: &[(&str, &str)]) -> model::Docs {
        files
            .iter()
            .map(|(p, raw)| {
                (
                    (*p).to_string(),
                    Arc::new(model::build((*raw).to_string(), syntax::parse(raw))),
                )
            })
            .collect()
    }

    /// Sync `docs` into `store` at `fingerprint` (ambient corpus, no mounts —
    /// mirrors the [`crate::build_memory`] reference build).
    pub(crate) fn sync_ambient(
        store: &mut SqlStore,
        docs: &model::Docs,
        fingerprint: &str,
    ) -> Option<AppendCounts> {
        let ambient = RootedCorpus::ambient(docs);
        store
            .sync(docs, &ambient, None, None, fingerprint, None)
            .expect("sync")
    }

    /// Per-surface digest over every column of every row across all 18
    /// caller-facing views (`doc`, `frontmatter`, `section`, `link`,
    /// `frontmatter_link`, `lock`, `tag`, `frontmatter_tag`,
    /// `frontmatter_fault`, `task`, `body`, `backlink`, `dangling`, `record`,
    /// `tag_all`, `base`, `base_view`, `base_formula`).
    const SURFACE_DIGESTS: &[(&str, &str)] = &[
        (
            "doc",
            "SELECT coalesce(md5(string_agg(path || '|' || file_rev || '|' || line_count::VARCHAR || '|' || bytes::VARCHAR, chr(10) ORDER BY path)), 'EMPTY') FROM doc",
        ),
        (
            "frontmatter",
            "SELECT coalesce(md5(string_agg(path || '|' || ord::VARCHAR || '|' || key || '|' || value || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev, chr(10) ORDER BY path, key)), 'EMPTY') FROM frontmatter",
        ),
        (
            "section",
            "SELECT coalesce(md5(string_agg(path || '|' || node_seq::VARCHAR || '|' || hpath || '|' || coalesce(n::VARCHAR,'~N~') || '|' || heading || '|' || level::VARCHAR || '|' || node_rev || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR, chr(10) ORDER BY path, node_seq)), 'EMPTY') FROM section",
        ),
        (
            "link",
            "SELECT coalesce(md5(string_agg(src_path || '|' || seq::VARCHAR || '|' || kind || '|' || target_raw || '|' || coalesce(heading,'~N~') || '|' || coalesce(block,'~N~') || '|' || coalesce(alias,'~N~') || '|' || coalesce(dest_path,'~N~') || '|' || coalesce(dest_root,'~N~') || '|' || coalesce(dest_root_path,'~N~') || '|' || coalesce(exclusion,'~N~') || '|' || coalesce(exclusion_path,'~N~') || '|' || resolved::VARCHAR || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev || '|' || coalesce(candidates::VARCHAR,'~N~'), chr(10) ORDER BY src_path, seq)), 'EMPTY') FROM link",
        ),
        (
            "frontmatter_link",
            "SELECT coalesce(md5(string_agg(src_path || '|' || seq::VARCHAR || '|' || key || '|' || target_raw || '|' || coalesce(dest_path,'~N~') || '|' || coalesce(candidates::VARCHAR,'~N~'), chr(10) ORDER BY src_path, seq)), 'EMPTY') FROM frontmatter_link",
        ),
        (
            "lock",
            "SELECT coalesce(md5(string_agg(src_path || '|' || seq::VARCHAR || '|' || object || '|' || coalesce(dest_path,'~N~') || '|' || arm || '|' || selector || '|' || coalesce(hpath,'~N~') || '|' || fingerprint || '|' || hash, chr(10) ORDER BY src_path, seq)), 'EMPTY') FROM lock",
        ),
        (
            "tag",
            "SELECT coalesce(md5(string_agg(path || '|' || seq::VARCHAR || '|' || tag || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev, chr(10) ORDER BY path, seq)), 'EMPTY') FROM tag",
        ),
        (
            "frontmatter_tag",
            "SELECT coalesce(md5(string_agg(path || '|' || seq::VARCHAR || '|' || tag || '|' || key || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev, chr(10) ORDER BY path, key, seq)), 'EMPTY') FROM frontmatter_tag",
        ),
        (
            "frontmatter_fault",
            "SELECT coalesce(md5(string_agg(path || '|' || line::VARCHAR || '|' || error, chr(10) ORDER BY path)), 'EMPTY') FROM frontmatter_fault",
        ),
        (
            "task",
            "SELECT coalesce(md5(string_agg(path || '|' || seq::VARCHAR || '|' || checked::VARCHAR || '|' || depth::VARCHAR || '|' || coalesce(section_seq::VARCHAR,'~N~') || '|' || coalesce(hpath,'~N~') || '|' || text || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev, chr(10) ORDER BY path, seq)), 'EMPTY') FROM task",
        ),
        (
            "body",
            "SELECT coalesce(md5(string_agg(path || '|' || seq::VARCHAR || '|' || coalesce(section_seq::VARCHAR,'~N~') || '|' || coalesce(hpath,'~N~') || '|' || text || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || coalesce(node_rev,'~N~'), chr(10) ORDER BY path, seq)), 'EMPTY') FROM body",
        ),
        (
            "backlink",
            "SELECT coalesce(md5(string_agg(path || '|' || src_path || '|' || kind || '|' || coalesce(alias,'~N~') || '|' || coalesce(key,'~N~'), chr(10) ORDER BY path, src_path, kind, alias, key)), 'EMPTY') FROM backlink",
        ),
        (
            "dangling",
            "SELECT coalesce(md5(string_agg(src_path || '|' || target_raw, chr(10) ORDER BY src_path, target_raw)), 'EMPTY') FROM dangling",
        ),
        (
            "record",
            "SELECT coalesce(md5(string_agg(path || '|' || coalesce(type,'~N~') || '|' || coalesce(status,'~N~') || '|' || coalesce(owner,'~N~') || '|' || coalesce(session,'~N~'), chr(10) ORDER BY path)), 'EMPTY') FROM record",
        ),
        (
            "tag_all",
            "SELECT coalesce(md5(string_agg(path || '|' || tag || '|' || source || '|' || span_start::VARCHAR || '|' || span_end::VARCHAR || '|' || node_rev, chr(10) ORDER BY path, tag, source, span_start)), 'EMPTY') FROM tag_all",
        ),
        (
            "base",
            "SELECT coalesce(md5(string_agg(path || '|' || coalesce(file_rev,'~N~') || '|' || coalesce(bytes::VARCHAR,'~N~') || '|' || coalesce(error,'~N~') || '|' || coalesce(filters,'~N~') || '|' || coalesce(properties,'~N~') || '|' || coalesce(extra,'~N~'), chr(10) ORDER BY path)), 'EMPTY') FROM base",
        ),
        (
            "base_view",
            "SELECT coalesce(md5(string_agg(path || '|' || ord::VARCHAR || '|' || coalesce(name,'~N~') || '|' || coalesce(type,'~N~') || '|' || coalesce(filters,'~N~') || '|' || coalesce(config,'~N~'), chr(10) ORDER BY path, ord)), 'EMPTY') FROM base_view",
        ),
        (
            "base_formula",
            "SELECT coalesce(md5(string_agg(path || '|' || ord::VARCHAR || '|' || coalesce(name,'~N~') || '|' || coalesce(expr,'~N~'), chr(10) ORDER BY path, ord)), 'EMPTY') FROM base_formula",
        ),
    ];

    pub(super) fn surface_digests(conn: &Connection) -> Vec<(&'static str, String)> {
        SURFACE_DIGESTS
            .iter()
            .map(|(name, sql)| {
                let d: String = conn
                    .query_row(sql, [], |r| r.get(0))
                    .unwrap_or_else(|e| panic!("digest {name}: {e}"));
                (*name, d)
            })
            .collect()
    }

    /// Assert the cache's caller surface equals a fresh ephemeral build of the
    /// same docs — the card-1/-2 acceptance, per surface.
    pub(super) fn assert_surface_matches_fresh(store: &SqlStore, docs: &model::Docs) {
        let fresh = crate::build_memory(docs, "b3b:reference").expect("fresh build");
        assert_eq!(
            surface_digests(store.connection()),
            surface_digests(&fresh),
            "cache latest views must be bit-identical to a fresh ephemeral build"
        );
    }

    pub(crate) fn tmp_store(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(SQL_CACHE_FILENAME)
    }

    /// [`SqlStore::open`] with a config baseline `DuckDB` reports back
    /// UNCHANGED — the opener for every test that asserts a GLOBAL setting's
    /// value comes back.
    ///
    /// `SqlStore::open` records the strings `DuckDB` reports, and for four of
    /// its 134 GLOBAL settings the reported string is not one `DuckDB` reports
    /// back identically after it has been `SET` again (measured on `DuckDB`
    /// v1.5.4: `memory_limit`, its alias `max_memory`, the derived
    /// `write_buffer_row_group_memory_limit`, and `default_order`, which
    /// reports `ASCENDING` and takes `ASC`). Byte sizes are formatted to one
    /// decimal, so a host whose value is not on that grid loses the
    /// remainder: 128 `GiB` of RAM → 80% default `102.400 GiB` → reported
    /// `102.3 GiB` → set back → `102.2 GiB`.
    ///
    /// A test that reads the setting at open and then asserts the restore
    /// reproduces THAT STRING is asserting on `DuckDB`'s own formatter, not on
    /// whose value came back, and it REDs on such a host with nothing wrong —
    /// which is what these tests did (card
    /// `duckdb-reported-global-setting-values-are-not-always-fixed-points`).
    /// Starting from settled values keeps the assertions EXACT — no tolerance,
    /// no ignored name — and makes them say the thing they are named for. On a
    /// host whose values already are fixed points, this is a no-op.
    pub(crate) fn open_settled(file: &Path) -> Result<SqlStore, ViewError> {
        let mut store = SqlStore::open(file)?;
        let settled = Arc::new(settle_global_config(store.connection()));
        *store.policy.baseline.lock().unwrap() = Arc::clone(&settled);
        store.baseline = settled;
        Ok(store)
    }

    /// Drive one instance's GLOBAL config onto values `DuckDB` reports back
    /// unchanged, and hand back the snapshot of them.
    ///
    /// Bounded on purpose: a setting that never reaches a fixed point makes
    /// this panic by name instead of turning the suite flaky. Three passes is
    /// the most `memory_limit` has needed here (`102.3` → `102.2` → `102.1` →
    /// `102.0 GiB`, each pass re-reading what the last one landed on).
    pub(crate) fn settle_global_config(conn: &Connection) -> Vec<(String, String)> {
        let mut snap = global_config_snapshot(conn).expect("config snapshot");
        for _ in 0..8 {
            for (name, was) in &snap {
                // One-way by `DuckDB`'s design; a settle pass has no business
                // touching that door (see `restore_global_config`'s residue).
                if name == "lock_configuration" {
                    continue;
                }
                let value = was.replace('\'', "''");
                // The names `DuckDB` refuses as input are exactly the ones
                // `restore_global_config` returns unrestored; they cannot
                // drift either, so ignoring the refusal here is the same
                // best-effort contract.
                let _ = conn.execute_batch(&format!("SET \"{name}\"='{value}';"));
            }
            let now = global_config_snapshot(conn).expect("config snapshot");
            if now == snap {
                return now;
            }
            snap = now;
        }
        panic!("a GLOBAL setting never reached a fixed point of DuckDB's own SET");
    }

    /// The dogfood-shaped fixture: frontmatter tags + alias, links (resolved,
    /// dangling, embed), tasks (document-level and governed), the `['']`
    /// heading hazard, and a card-shaped doc.
    pub(crate) fn fixture_v1() -> model::Docs {
        corpus(&[
            (
                "a.md",
                "---\ntitle: Alpha\ntags: [x/one, x/two]\n---\n- [ ] doc-level task\n\n# Top\nintro\n## Sub\n- [x] task under Sub\n\nsee [[b]] and [[missing]] and ![[b]]\n",
            ),
            (
                "b.md",
                "#\n- [ ] task under the empty heading\nsee [[Fancy Name]] and [[newdoc]]\n",
            ),
            (
                "cards/c.md",
                "---\ntype: task\nstatus: todo\nowner: w1\nsession: s\n---\n# C\nbody [[a]]\n",
            ),
        ])
    }

    /// Every relation's column list, schema-qualified, as `DuckDB`'s catalog
    /// reports it — the caller's self-service discovery route.
    fn columns_by_relation(conn: &Connection) -> Vec<(String, String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT table_schema, table_name, \
                        string_agg(column_name, ', ' ORDER BY ordinal_position) \
                 FROM information_schema.columns \
                 GROUP BY table_schema, table_name \
                 ORDER BY table_schema, table_name",
            )
            .expect("prepare catalog query");
        let mut rows = stmt.query([]).expect("catalog query");
        let mut out = Vec::new();
        while let Some(r) = rows.next().expect("catalog row") {
            out.push((
                r.get(0).expect("schema"),
                r.get(1).expect("name"),
                r.get(2).expect("columns"),
            ));
        }
        out
    }

    /// Just the caller-facing `main` schema, as `(relation, column list)`.
    fn main_face(conn: &Connection) -> Vec<(String, String)> {
        columns_by_relation(conn)
            .into_iter()
            .filter(|(schema, ..)| schema == "main")
            .map(|(_, name, columns)| (name, columns))
            .collect()
    }

    /// The cache file's caller-facing `main` face is exactly the ephemeral
    /// build's face — same relations, same column lists, in order. The stamp
    /// `_meridian_view` is the one deliberate divergence (a view over the pin
    /// ledger here, a singleton table there), so it is compared by name only.
    ///
    /// The guard the card sql-information-schema-doubling asked for: a
    /// projection that arrived with a column twice, dropped one, or drifted
    /// from the ephemeral lane fails here. It also pins the discriminator
    /// behind the reported "doubling": `hist` is a SEPARATE schema carrying
    /// same-named tables (`doc`, `section`, `task`), so a caller aggregate
    /// that groups by `table_name` alone merges two real relations into one
    /// false list. Qualified by schema — the route below — every column is
    /// reported exactly once.
    #[test]
    fn main_face_columns_match_the_ephemeral_build_exactly() {
        let docs = fixture_v1();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &docs, "b3b:v1").expect("cold build");

        let cached = main_face(store.connection());
        let fresh = crate::build_memory(&docs, "b3b:reference").expect("fresh build");
        let ephemeral = main_face(&fresh);

        // The ephemeral lane has no hist twin, so its face IS the contract.
        assert_eq!(
            cached.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            ephemeral.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            "the cache must serve the ephemeral build's relations"
        );
        for ((name, cols), (_, ref_cols)) in cached.iter().zip(&ephemeral) {
            if name == "_meridian_view" {
                continue; // the ruled divergence (see doc comment)
            }
            assert_eq!(cols, ref_cols, "main.{name} columns drifted from the build");
        }
        // 12 md relations + the three `.base` relations (`base-projection.md`
        // §4) + `body` (`body-projection.md`) + `frontmatter_fault` +
        // `frontmatter_link` + `lock`, all under the same latest-view protocol.
        assert_eq!(cached.len(), 19, "19 caller-facing relations");

        // Each column once, per relation — the literal card assertion.
        for (name, columns) in &cached {
            let listed: Vec<&str> = columns.split(", ").collect();
            let unique: BTreeSet<&str> = listed.iter().copied().collect();
            assert_eq!(
                listed.len(),
                unique.len(),
                "main.{name} reports a column more than once: {columns}"
            );
        }
    }

    #[test]
    fn cold_build_matches_ephemeral_projection_bit_identically() {
        let docs = fixture_v1();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");

        let counts = sync_ambient(&mut store, &docs, "b3b:v1").expect("cold build appends");
        assert_eq!(counts.generation, 1);
        assert_eq!(counts.added, 3);
        assert_eq!((counts.changed, counts.removed), (0, 0));

        assert_surface_matches_fresh(&store, &docs);

        // The stamp view serves the pin.
        let as_of: String = store
            .connection()
            .query_row("SELECT as_of_fingerprint FROM _meridian_view", [], |r| {
                r.get(0)
            })
            .expect("stamp");
        assert_eq!(as_of, "b3b:v1");
    }

    /// A cold build with more body text than one batch must never stage every
    /// body's owned text together. It also verifies dedup and the single pin
    /// across that boundary.
    #[test]
    fn cold_build_bounds_staged_body_text_across_batches() {
        let body = "x".repeat(1024 * 1024);
        let docs: model::Docs = (0..40)
            .map(|i| {
                let path = format!("doc-{i:02}.md");
                let raw = format!("# Document {i}\n{body}\n");
                let parsed = syntax::parse(&raw);
                (path, Arc::new(model::build(raw, parsed)))
            })
            .collect();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        MAX_STAGED_BODY_BYTES.with(|peak| peak.set(0));
        sync_ambient(&mut store, &docs, "b3b:batch-v1").expect("cold build");

        let peak = MAX_STAGED_BODY_BYTES.with(std::cell::Cell::get);
        assert!(
            peak <= 33 * 1024 * 1024,
            "one batch may stage 32 MiB plus one document, not all 40 MiB; staged={peak}"
        );
        let count = |store: &SqlStore, sql: &str| -> i64 {
            store
                .connection()
                .query_row(sql, [], |r| r.get(0))
                .expect("count")
        };
        assert_eq!(count(&store, "SELECT count(*) FROM doc"), 40);
        assert_eq!(count(&store, "SELECT count(*) FROM body"), 40);
        assert_eq!(count(&store, "SELECT count(*) FROM hist.body_text"), 1);
        assert_eq!(count(&store, "SELECT count(*) FROM hist.pin"), 1);

        let changed: model::Docs = (0..40)
            .map(|i| {
                let path = format!("doc-{i:02}.md");
                let raw = format!("# Document {i}\n{}\n", "y".repeat(1024 * 1024));
                let parsed = syntax::parse(&raw);
                (path, Arc::new(model::build(raw, parsed)))
            })
            .collect();
        MAX_STAGED_BODY_BYTES.with(|peak| peak.set(0));
        let appended = sync_ambient(&mut store, &changed, "b3b:batch-v2").expect("changed append");
        assert_eq!((appended.generation, appended.changed), (2, 40));
        let peak = MAX_STAGED_BODY_BYTES.with(std::cell::Cell::get);
        assert!(peak <= 33 * 1024 * 1024, "changed append staged={peak}");
        assert_eq!(count(&store, "SELECT count(*) FROM doc"), 40);
        assert_eq!(count(&store, "SELECT count(*) FROM body"), 40);
        assert_eq!(count(&store, "SELECT count(*) FROM hist.body_text"), 2);
        assert_eq!(
            count(&store, "SELECT count(*) FROM hist.doc WHERE gen = 2"),
            40
        );
        assert_eq!(count(&store, "SELECT count(*) FROM hist.pin"), 2);
    }

    /// The cache's physical row groups and eager completed-group flush are
    /// selected before the first append. A cloned caller read must resolve
    /// the attached cache as its current catalog, including after reopen.
    #[test]
    fn resident_cache_uses_bounded_row_group_catalog() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("fresh open");
        let setting: String = store
            .connection()
            .query_row(
                "SELECT current_setting('write_buffer_row_group_count')::VARCHAR",
                [],
                |r| r.get(0),
            )
            .expect("flush policy");
        assert_eq!(setting, "1", "one completed row group must flush");
        let catalog: String = store
            .connection()
            .query_row("SELECT current_database()", [], |r| r.get(0))
            .expect("current catalog");
        assert_eq!(catalog, SQL_CACHE_CATALOG);

        sync_ambient(&mut store, &fixture_v1(), "b3b:catalog").expect("cold append");
        let (_, rows) = store
            .query("SELECT count(*) FROM doc")
            .expect("lane")
            .expect("query");
        assert_eq!(rows, vec![vec![Json::from(3)]]);
        drop(store);

        let reopened = SqlStore::open(&file).expect("reopen");
        assert_eq!(reopened.pin().expect("pin").expect("pinned").generation, 1);
        let (_, rows) = reopened
            .query("SELECT count(*) FROM doc")
            .expect("lane")
            .expect("query");
        assert_eq!(rows, vec![vec![Json::from(3)]]);
    }

    /// The byte target is not a document-size refusal. A single oversized
    /// body is appended intact, and its size is the explicit outlier in any
    /// peak claim for such a corpus.
    #[test]
    fn a_body_larger_than_one_batch_is_not_truncated_or_refused() {
        let body = "z".repeat(STAGED_BATCH_BYTES + 1024);
        let raw = format!("# Large\n{body}\n");
        let docs = corpus(&[("large.md", &raw)]);
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &docs, "b3b:oversized").expect("oversized append");
        let length: i64 = store
            .connection()
            .query_row("SELECT length(text) FROM body", [], |r| r.get(0))
            .expect("body length");
        assert_eq!(length, i64::try_from(body.len() + 1).expect("fits"));
        assert_eq!(store.pin().expect("pin").expect("pinned").generation, 1);
    }

    #[test]
    fn sync_at_the_pinned_fingerprint_is_a_noop() {
        let docs = fixture_v1();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &docs, "b3b:v1").expect("cold");
        assert!(sync_ambient(&mut store, &docs, "b3b:v1").is_none());
        assert_eq!(store.pin().expect("pin").expect("pinned").generation, 1);
    }

    #[test]
    fn append_is_delta_grain_and_latest_views_match_fresh_build() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let v1 = fixture_v1();
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");

        // Move the corpus: change a.md, add newdoc.md (b.md's [[newdoc]] was
        // dangling and must now resolve WITHOUT b.md changing), remove
        // cards/c.md.
        let v2 = corpus(&[
            (
                "a.md",
                "---\ntitle: Alpha\ntags: [x/one]\n---\n# Top\nchanged body\n\nsee [[b]] and [[missing]]\n",
            ),
            (
                "b.md",
                "#\n- [ ] task under the empty heading\nsee [[Fancy Name]] and [[newdoc]]\n",
            ),
            ("newdoc.md", "# New\nfresh page\n"),
        ]);
        let counts = sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert_eq!(counts.generation, 2);
        assert_eq!(counts.added, 1, "newdoc.md");
        assert_eq!(counts.removed, 1, "cards/c.md");
        // changed = a.md (content) + b.md (resolution-affected by newdoc).
        assert_eq!(counts.changed, 2);

        // O(k): gen-2 doc rows = re-projected + tombstones, never the corpus.
        let gen2_rows: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM hist.doc WHERE gen = 2", [], |r| {
                r.get(0)
            })
            .expect("count");
        assert_eq!(gen2_rows, 4, "a.md + b.md + newdoc.md + c.md tombstone");

        assert_surface_matches_fresh(&store, &v2);

        // The previously-dangling [[newdoc]] resolved without b.md changing.
        let resolved: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM link WHERE src_path = 'b.md' AND dest_path = 'newdoc.md'",
                [],
                |r| r.get(0),
            )
            .expect("resolved");
        assert_eq!(resolved, 1);
    }

    /// The resolution scan's `DuckDB` filter misses no row the exact test
    /// takes. `[[NEWDOC.md]]` reaches it through the ASCII lowercasing;
    /// `[[İstanbul]]` because a non-ASCII target always passes: Rust
    /// lowercases `İ` to `i̇` (two characters), a full case mapping `DuckDB`'s
    /// `lower` need not share, so the filter never decides such a target.
    #[test]
    fn a_born_name_reprojects_upper_case_and_non_ascii_links_to_it() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let pages = [
            ("upper.md", "# Upper\nsee [[NEWDOC.md]]\n"),
            ("turkish.md", "# Turkish\nsee [[İstanbul]]\n"),
            ("other.md", "# Other\nsee [[elsewhere]]\n"),
        ];
        sync_ambient(&mut store, &corpus(&pages), "b3b:v1").expect("cold");

        let mut born = pages.to_vec();
        born.extend([("newdoc.md", "# New\n"), ("İstanbul.md", "# City\n")]);
        let v2 = corpus(&born);
        let counts = sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert_eq!(counts.added, 2);
        assert_eq!(
            counts.changed, 2,
            "upper.md and turkish.md re-project; other.md does not"
        );
        assert_surface_matches_fresh(&store, &v2);
        let dest = |src: &str| -> Option<String> {
            store
                .connection()
                .query_row(
                    "SELECT dest_path FROM link WHERE src_path = ?",
                    [src],
                    |r| r.get(0),
                )
                .expect("the link row")
        };
        assert_eq!(dest("upper.md").as_deref(), Some("newdoc.md"));
        assert_eq!(dest("turkish.md").as_deref(), Some("İstanbul.md"));
    }

    /// A rooted link written before its target exists resolves once the
    /// target is born in the OTHER root, with no ambient motion and no
    /// rebuild (module docs § Rooted rows). The ambient fingerprint never
    /// moves here, so only the rooted re-resolution can catch it.
    #[test]
    fn a_rooted_target_born_later_resolves_at_an_unchanged_fingerprint() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let ambient = corpus(&[
            ("page.md", "# Page\n\nsee [[b:x.md]] and [[local]]\n"),
            ("local.md", "# Local\n"),
        ]);
        let root = addr::MountName::parse("b").expect("a name");
        let mounts = addr::MountSet::new([root.clone()]);
        let dest = |store: &SqlStore| -> Option<String> {
            store
                .connection()
                .query_row(
                    "SELECT dest_root FROM link WHERE target_raw = 'b:x.md'",
                    [],
                    |r| r.get(0),
                )
                .expect("the rooted row")
        };

        let before = corpus(&[("other.md", "# Other\n")]);
        let rooted = RootedCorpus::ambient(&ambient).with_root(root.clone(), &before);
        store
            .sync(&ambient, &rooted, Some(&mounts), None, "b3b:v1", None)
            .expect("cold");
        assert_eq!(dest(&store), None, "x.md is not in b yet: unresolved");

        let after = corpus(&[("other.md", "# Other\n"), ("x.md", "# X\n")]);
        let rooted = RootedCorpus::ambient(&ambient).with_root(root, &after);
        let counts = store
            .sync(&ambient, &rooted, Some(&mounts), None, "b3b:v1", None)
            .expect("sync");
        assert_eq!(
            dest(&store).as_deref(),
            Some("b"),
            "x.md born in b: resolved"
        );
        assert_eq!(
            counts.map(|c| c.changed),
            Some(1),
            "rooted motion appends at an unchanged fingerprint; page.md alone re-projects"
        );

        // Settled: the next sync at the same state is a no-op again.
        assert!(
            store
                .sync(&ambient, &rooted, Some(&mounts), None, "b3b:v1", None)
                .expect("sync")
                .is_none()
        );
    }

    /// Spec §7.1 test 3: an identical chunk in two docs stores ONE
    /// `hist.body_text` row, and an edit that leaves a chunk's bytes unchanged
    /// appends no new text row for it — the content-address dedup that keeps
    /// the append-only file from re-storing unchanged text.
    #[test]
    fn body_text_dedups_across_paths_and_generations() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let shared = "# H\nshared body\n";
        let v1 = corpus(&[
            ("x.md", shared),
            ("y.md", shared),
            ("z.md", "# Z\nown body\n"),
        ]);
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");

        let count = |store: &SqlStore, sql: &str| -> i64 {
            store
                .connection()
                .query_row(sql, [], |r| r.get(0))
                .expect("count")
        };
        // x.md and y.md share one chunk ("shared body\n"); z.md adds one.
        let texts_v1 = count(&store, "SELECT count(*) FROM hist.body_text");
        assert_eq!(texts_v1, 2, "identical chunks share one text row");

        // Edit z.md only; x.md/y.md untouched, their chunk text unchanged.
        let v2 = corpus(&[
            ("x.md", shared),
            ("y.md", shared),
            ("z.md", "# Z\nedited body\n"),
        ]);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        let texts_v2 = count(&store, "SELECT count(*) FROM hist.body_text");
        assert_eq!(
            texts_v2,
            texts_v1 + 1,
            "only the edited chunk's new bytes store a text row"
        );
        assert_surface_matches_fresh(&store, &v2);
    }

    /// Spec §7.1 test 4: a heading-only rename moves the section's CAS token
    /// but stores no new chunk text — heading lines are in no chunk, so the
    /// dedup survives the rename.
    #[test]
    fn heading_rename_leaves_body_text_count_unchanged() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let v1 = corpus(&[("a.md", "# Alpha\nstable body\n")]);
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");
        let rev_v1: String = store
            .connection()
            .query_row("SELECT node_rev FROM body WHERE path = 'a.md'", [], |r| {
                r.get(0)
            })
            .expect("rev");

        let v2 = corpus(&[("a.md", "# Alpha2\nstable body\n")]);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        let texts: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM hist.body_text", [], |r| r.get(0))
            .expect("count");
        assert_eq!(texts, 1, "the rename stored no new chunk text");
        let rev_v2: String = store
            .connection()
            .query_row("SELECT node_rev FROM body WHERE path = 'a.md'", [], |r| {
                r.get(0)
            })
            .expect("rev");
        assert_ne!(rev_v1, rev_v2, "the CAS token moved with the heading");
        assert_surface_matches_fresh(&store, &v2);
    }

    /// The strict-YAML verdict rides the append like every per-page relation:
    /// a fault appears with its page, clears when the page is fixed, and the
    /// latest view equals a fresh build at each step.
    #[test]
    fn a_frontmatter_fault_appears_and_clears_with_its_page() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let faults = |store: &SqlStore| -> Vec<(String, u64)> {
            let mut stmt = store
                .connection()
                .prepare("SELECT path, line FROM frontmatter_fault ORDER BY path")
                .expect("prepare");
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .map(|r| r.expect("row"))
                .collect()
        };
        let v1 = corpus(&[
            ("bad.md", "---\ntype: note\ndescription: a: b\n---\n# Bad\n"),
            ("good.md", "---\ndescription: \"a: b\"\n---\n# Good\n"),
        ]);
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");
        assert_eq!(faults(&store), vec![("bad.md".to_owned(), 3)]);
        assert_surface_matches_fresh(&store, &v1);

        let v2 = corpus(&[
            (
                "bad.md",
                "---\ntype: note\ndescription: \"a: b\"\n---\n# Bad\n",
            ),
            ("good.md", "---\ndescription: \"a: b\"\n---\n# Good\n"),
        ]);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert!(faults(&store).is_empty(), "the fixed page clears its fault");
        assert_surface_matches_fresh(&store, &v2);
    }

    #[test]
    fn a_page_added_later_re_resolves_an_unchanged_pages_frontmatter_link() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        // c/p.md names x in frontmatter alone — no body link reaches x.
        let mut files = vec![
            ("a/x.md", "# A x\n"),
            ("c/p.md", "---\nsource: \"[[x]]\"\n---\n# P\n"),
        ];
        let v1 = corpus(&files);
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");
        let row = |store: &SqlStore| -> (String, Option<String>) {
            store
                .connection()
                .query_row(
                    "SELECT dest_path, candidates::VARCHAR FROM frontmatter_link \
                     WHERE src_path = 'c/p.md'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("one frontmatter link")
        };
        assert_eq!(row(&store), ("a/x.md".to_owned(), None));

        // A sibling x appears; c/p.md is unchanged and its link moves to it.
        files.push(("c/x.md", "# C x\n"));
        let v2 = corpus(&files);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert_eq!(
            row(&store),
            ("c/x.md".to_owned(), Some("[a/x.md, c/x.md]".to_owned()))
        );
        assert_surface_matches_fresh(&store, &v2);
    }

    #[test]
    fn a_page_added_later_re_resolves_an_unchanged_pages_pin() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        // c/p.md names x in its lock block alone — no link reaches x.
        let pinning = "# P\n\n```meridian-lock\nversion: 2\npins:\n  - object: \"[[x]]\"\n    \
                       hash: \"h\"\n    path: []\n    fingerprint: \"fp1.span2.b3.aa\"\n```\n";
        let mut files = vec![("a/x.md", "# A x\n"), ("c/p.md", pinning)];
        let v1 = corpus(&files);
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");
        let dest = |store: &SqlStore| -> Option<String> {
            store
                .connection()
                .query_row(
                    "SELECT dest_path FROM lock WHERE src_path = 'c/p.md'",
                    [],
                    |r| r.get(0),
                )
                .expect("one pin")
        };
        assert_eq!(dest(&store).as_deref(), Some("a/x.md"));

        // A sibling x appears; c/p.md is unchanged and its pin moves to it.
        files.push(("c/x.md", "# C x\n"));
        let v2 = corpus(&files);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert_eq!(dest(&store).as_deref(), Some("c/x.md"));
        assert_surface_matches_fresh(&store, &v2);
    }

    #[test]
    fn alias_appearing_on_a_changed_doc_re_resolves_unchanged_docs() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let v1 = fixture_v1();
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");

        // a.md gains the alias b.md's [[Fancy Name]] has been dangling on.
        let mut files = vec![
            (
                "a.md",
                "---\ntitle: Alpha\naliases: [Fancy Name]\n---\n# Top\n",
            ),
            (
                "b.md",
                "#\n- [ ] task under the empty heading\nsee [[Fancy Name]] and [[newdoc]]\n",
            ),
            (
                "cards/c.md",
                "---\ntype: task\nstatus: todo\nowner: w1\nsession: s\n---\n# C\nbody [[a]]\n",
            ),
        ];
        let v2 = corpus(&files);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");
        assert_surface_matches_fresh(&store, &v2);
        let dest: String = store
            .connection()
            .query_row(
                "SELECT dest_path FROM link WHERE src_path = 'b.md' AND target_raw = 'Fancy Name'",
                [],
                |r| r.get(0),
            )
            .expect("alias resolution");
        assert_eq!(dest, "a.md");

        // And the alias leaving re-danglifies it (old alias read from the
        // cache's own frontmatter rows).
        files[0] = ("a.md", "---\ntitle: Alpha\n---\n# Top\n");
        let v3 = corpus(&files);
        sync_ambient(&mut store, &v3, "b3b:v3").expect("append 2");
        assert_surface_matches_fresh(&store, &v3);
        let dangling: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM dangling WHERE src_path = 'b.md' AND target_raw = 'Fancy Name'",
                [],
                |r| r.get(0),
            )
            .expect("dangling again");
        assert_eq!(dangling, 1);
    }

    #[test]
    fn uncommitted_append_rolls_back_whole_and_retry_converges() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        let v1 = fixture_v1();
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");

        // A torn append: data rows land in an open transaction, no pin row,
        // and the holder dies (drop = no COMMIT).
        store
            .connection()
            .execute_batch(
                "BEGIN; INSERT INTO hist.doc (path, gen, tombstone) VALUES ('torn.md', 99, false);",
            )
            .expect("torn insert");
        drop(store);

        // The file is at the old pin — or the new one; never between.
        let mut store = SqlStore::open(&file).expect("reopen");
        let pin = store.pin().expect("pin").expect("pinned");
        assert_eq!((pin.generation, pin.fingerprint.as_str()), (1, "b3b:v1"));
        let torn: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM hist.doc WHERE path = 'torn.md'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(torn, 0, "the torn transaction left nothing");

        // The retry re-derives the same delta and converges.
        let v2 = corpus(&[("a.md", "# Only\n")]);
        sync_ambient(&mut store, &v2, "b3b:v2").expect("retry");
        assert_surface_matches_fresh(&store, &v2);
    }

    /// The count-one write buffer can send completed 2,048-row groups to
    /// disk before COMMIT. A rollback after two such groups still leaves the
    /// prior pin and content-addressed text exactly where they were.
    #[test]
    fn completed_row_groups_rollback_with_the_generation() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let before: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM hist.body_text", [], |r| r.get(0))
            .expect("before");

        store.connection().execute_batch("BEGIN").expect("begin");
        {
            let mut app = store
                .connection()
                .appender_to_db("body_text", "hist")
                .expect("appender");
            let body = "t".repeat(1024);
            for i in 0..4096u64 {
                let row = [Value::Text(format!("{i:064x}")), Value::Text(body.clone())];
                app.append_row(duckdb::appender_params_from_iter(row.iter()))
                    .expect("append");
            }
            app.flush().expect("flush two groups");
        }
        let inside: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM hist.body_text", [], |r| r.get(0))
            .expect("inside");
        assert_eq!(inside, before + 4096);
        store
            .connection()
            .execute_batch("ROLLBACK")
            .expect("rollback");
        drop(store);

        let reopened = SqlStore::open(&file).expect("reopen");
        assert_eq!(reopened.pin().expect("pin").expect("pinned").generation, 1);
        let after: i64 = reopened
            .connection()
            .query_row("SELECT count(*) FROM hist.body_text", [], |r| r.get(0))
            .expect("after");
        assert_eq!(after, before, "uncommitted groups were discarded");
    }

    #[test]
    fn foreign_cache_schema_version_recreates_the_file() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        // A future schema lands a pin this build does not understand.
        store
            .connection()
            .execute(
                "INSERT INTO hist.pin VALUES (2, 'b3b:v1', now(), 0, 0, 0, 'future', 999, NULL)",
                [],
            )
            .expect("future pin");
        drop(store);
        let store = SqlStore::open(&file).expect("reopen");
        assert!(
            store.pin().expect("pin").is_none(),
            "a foreign-schema file is deleted and cold-started, never migrated"
        );
    }

    /// Version 16 used `DuckDB`'s default physical row groups. Attaching that
    /// file with the new option is allowed, so the pin version must force a
    /// cold rebuild before any old group is reused.
    #[test]
    fn prior_physical_row_group_cache_is_rebuilt() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let legacy = Connection::open(&file).expect("legacy direct open");
        init_cache_schema(&legacy).expect("legacy schema");
        legacy
            .execute(
                "INSERT INTO hist.pin (gen, fingerprint, cache_schema_version) \
                 VALUES (1, 'b3b:old', 16)",
                [],
            )
            .expect("legacy pin");
        drop(legacy);

        let store = SqlStore::open(&file).expect("rebuild old layout");
        assert!(
            store.pin().expect("pin").is_none(),
            "old cache was recreated"
        );
        let catalog: String = store
            .connection()
            .query_row("SELECT current_database()", [], |r| r.get(0))
            .expect("catalog");
        assert_eq!(catalog, SQL_CACHE_CATALOG);
    }

    #[test]
    fn domain_rule_prefix_change_cold_rebuilds_never_appends() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let docs = fixture_v1();
        sync_ambient(&mut store, &docs, "b3b:v1").expect("cold");
        let counts = sync_ambient(&mut store, &docs, "b3c:v1").expect("rule change");
        assert_eq!(
            counts.generation, 1,
            "same hex under a different prefix must never compare equal — the file cold-rebuilds"
        );
        assert_eq!(
            store.pin().expect("pin").expect("pinned").fingerprint,
            "b3c:v1"
        );
    }

    // ---- Query lane (card 3) ---------------------------------------------

    // Card sql-scalar-type-render (dogfood r6 § S1): every scalar family
    // renders as its SQL text, never a Rust-Arrow Debug repr. Expected
    // strings are pinned against raw DuckDB v1.5.4 (`SET TimeZone='UTC'`
    // for the tz families) — the round's second instrument.
    #[test]
    fn scalar_families_render_as_duckdb_text_never_debug_reprs() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (cols, rows) = store
            .query(
                "SELECT TIMESTAMP '2026-08-14 12:00:00' AS ts, \
                        TIMESTAMP '2026-08-14 12:00:00.120000' AS ts_frac, \
                        TIMESTAMPTZ '2026-08-14 12:00:00+00' AS tstz, \
                        DATE '2026-08-14' AS d, \
                        TIME '13:02:03.500000' AS t, \
                        INTERVAL 3 DAY AS iv, \
                        1.5::DECIMAL(4,2) AS dec, \
                        {'k': 1} AS strct, \
                        'small'::ENUM('small','big') AS e, \
                        union_value(num := 2) AS u, \
                        [TIMESTAMP '2026-08-14 12:00:00', NULL] AS arr",
            )
            .expect("lane")
            .expect("select");
        let row = &rows[0];

        // The column register speaks DuckDB's names for the same families —
        // never an arrow Debug repr like `Timestamp(Microsecond, None)`.
        let tys: Vec<&str> = cols.iter().map(|c| c.ty.as_str()).collect();
        assert_eq!(
            tys,
            [
                "TIMESTAMP",
                "TIMESTAMP",
                "TIMESTAMP WITH TIME ZONE",
                "DATE",
                "TIME",
                "INTERVAL",
                "DECIMAL(4,2)",
                "STRUCT",
                "ENUM",
                "UNION",
                "LIST",
            ],
        );

        assert_eq!(
            row[0],
            Json::String("2026-08-14 12:00:00".into()),
            "TIMESTAMP"
        );
        assert_eq!(
            row[1],
            Json::String("2026-08-14 12:00:00.12".into()),
            "fractional seconds trim trailing zeros"
        );
        assert_eq!(
            row[2],
            Json::String("2026-08-14 12:00:00+00".into()),
            "TIMESTAMPTZ carries the UTC marker (the engine has no ICU; values are UTC)"
        );
        assert_eq!(row[3], Json::String("2026-08-14".into()), "DATE");
        assert_eq!(row[4], Json::String("13:02:03.5".into()), "TIME");
        assert_eq!(row[5], Json::String("3 days".into()), "INTERVAL");
        assert_eq!(
            row[6],
            Json::String("1.50".into()),
            "DECIMAL keeps its declared scale"
        );
        assert_eq!(row[7], Json::String("{'k': 1}".into()), "STRUCT");
        assert_eq!(row[8], Json::String("small".into()), "ENUM");
        assert_eq!(row[9], Json::from(2_i64), "UNION renders its member");
        assert_eq!(
            row[10],
            Json::Array(vec![Json::String("2026-08-14 12:00:00".into()), Json::Null]),
            "list elements are SQL text; the ruled ` / ` join stays with the face"
        );
    }

    // UHUGEINT (its own value family since duckdb 1.10505): a number while it
    // fits JSON's integer lane, its decimal text past it — never a repr.
    #[test]
    fn uhugeint_cells_render_as_numbers_or_decimal_text() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (_, rows) = store
            .query(
                "SELECT 7::UHUGEINT AS small, \
                        340282366920938463463374607431768211455::UHUGEINT AS max",
            )
            .expect("lane")
            .expect("select");
        assert_eq!(rows[0][0], Json::from(7_u64), "fits u64");
        assert_eq!(
            rows[0][1],
            Json::String("340282366920938463463374607431768211455".into()),
            "u128::MAX as decimal text"
        );
    }

    // The nested-context quoting is DuckDB's own nested-to-varchar rule
    // (LOOKUP_TABLE specials + empty/leading-trailing-space/ci-NULL; struct
    // keys always quoted; union members never) — pinned against v1.5.4.
    #[test]
    fn nested_values_quote_exactly_as_duckdb_would() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (_, rows) = store
            .query(
                "SELECT {'k': 'abc'} AS plain, \
                        {'s': 'it''s'} AS esc, \
                        {'k': NULL} AS n, \
                        {'k': TIMESTAMP '2026-08-14 12:00:00'} AS ts, \
                        {'a': [1,2], 'b': {'x': 'y y'}} AS deep, \
                        MAP([1,2],['a','b']) AS m, \
                        MAP([TIMESTAMP '2026-08-14 12:00:00'],[1]) AS mts, \
                        [union_value(s := 'a,b')] AS uraw",
            )
            .expect("lane")
            .expect("select");
        let row = &rows[0];

        assert_eq!(
            row[0],
            Json::String("{'k': abc}".into()),
            "plain strings stay bare"
        );
        assert_eq!(
            row[1],
            Json::String(r"{'s': 'it\'s'}".into()),
            "a quote forces quoting; escape is backslash"
        );
        assert_eq!(
            row[2],
            Json::String("{'k': NULL}".into()),
            "NULL is the bare word"
        );
        assert_eq!(
            row[3],
            Json::String("{'k': '2026-08-14 12:00:00'}".into()),
            "a nested timestamp quotes (its text carries `:`)"
        );
        assert_eq!(
            row[4],
            Json::String("{'a': [1, 2], 'b': {'x': y y}}".into()),
            "containers nest with `, ` joins; inner space alone never quotes"
        );
        assert_eq!(row[5], Json::String("{1=a, 2=b}".into()), "MAP is `k=v`");
        assert_eq!(
            row[6],
            Json::String("{'2026-08-14 12:00:00'=1}".into()),
            "map keys follow the same quoting rule"
        );
        assert_eq!(
            row[7],
            Json::Array(vec![Json::String("a,b".into())]),
            "a union member never quotes, even where the rule would"
        );
    }

    #[test]
    fn query_lane_rolls_back_dml_and_the_file_stays_durable_free() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let before: i64 = store
            .connection()
            .query_row("SELECT sum(bytes)::BIGINT FROM doc", [], |r| r.get(0))
            .expect("sum");

        // DML against hist executes (visible to its own statement) …
        let (cols, rows) = store
            .query("UPDATE hist.doc SET bytes = 0")
            .expect("lane")
            .expect("dml accepted");
        assert_eq!(cols[0].name, "Count");
        assert!(rows[0][0].as_i64().unwrap_or(0) > 0, "rows were touched");

        // … and nothing durable moved.
        let after: i64 = store
            .connection()
            .query_row("SELECT sum(bytes)::BIGINT FROM doc", [], |r| r.get(0))
            .expect("sum after");
        assert_eq!(before, after, "the rollback lane keeps DML ephemeral");
    }

    #[test]
    fn update_on_a_latest_view_refuses_with_the_teaching() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let err = store
            .query("UPDATE doc SET bytes = 0")
            .expect("lane")
            .expect_err("views refuse DML");
        assert!(
            err.contains("Can only update base table"),
            "DuckDB's own words stay verbatim: {err}"
        );
        assert!(
            err.contains("hist"),
            "the refusal teaches the hist lane (OQ1): {err}"
        );
    }

    #[test]
    fn concurrent_writers_surface_duckdbs_own_conflict_verbatim() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let c1 = store.connection().try_clone().expect("clone 1");
        let c2 = store.connection().try_clone().expect("clone 2");
        c1.execute_batch("USE sql").expect("catalog 1");
        c2.execute_batch("USE sql").expect("catalog 2");
        c1.execute_batch("BEGIN").expect("begin 1");
        c2.execute_batch("BEGIN").expect("begin 2");
        c1.execute("UPDATE hist.doc SET bytes = 1", [])
            .expect("first writer wins");
        let conflict = c2
            .execute("UPDATE hist.doc SET bytes = 2", [])
            .expect_err("optimistic MVCC aborts the second writer");
        assert!(
            !conflict.to_string().is_empty(),
            "the conflict is surfaced verbatim, retryable"
        );
        let _ = c1.execute_batch("ROLLBACK");
        let _ = c2.execute_batch("ROLLBACK");
    }

    /// One doc count out of a store, through a caller-owned read.
    fn count_docs(read: SqlRead) -> i64 {
        let (_, rows) = read
            .run("SELECT count(*)::BIGINT FROM doc")
            .expect("lane")
            .expect("query");
        rows[0][0].as_i64().expect("bigint")
    }

    /// **The assumption the whole split rests on**, asserted rather than
    /// trusted: `begin_read`'s `BEGIN` pins the snapshot AT THAT CALL, so an
    /// append committed afterwards is invisible to it.
    ///
    /// If `DuckDB` deferred the snapshot to the first statement instead, the
    /// serve path would hand back rows NEWER than the `as_of` fingerprint it
    /// reports — a freshness lie (§Q3 honest tense) that no other test on this
    /// path would catch, because single-caller runs never have a second
    /// appender.
    #[test]
    fn a_read_opened_before_an_append_does_not_see_that_append() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let v1 = fixture_v1();
        sync_ambient(&mut store, &v1, "b3b:v1").expect("cold");
        let before = count_docs(store.begin_read().expect("read"));

        // The read is opened FIRST, then the corpus grows under it.
        let read = store.begin_read().expect("read");
        let mut v2 = v1.clone();
        v2.insert(
            "late.md".to_owned(),
            Arc::new(model::build(
                "# Late\nappended after the read opened\n".to_owned(),
                syntax::parse("# Late\nappended after the read opened\n"),
            )),
        );
        sync_ambient(&mut store, &v2, "b3b:v2").expect("append");

        assert_eq!(
            count_docs(store.begin_read().expect("read")),
            before + 1,
            "a read opened AFTER the append must see it — otherwise this test \
             proves nothing about the one opened before"
        );
        assert_eq!(
            count_docs(read),
            before,
            "the read's snapshot was pinned by its BEGIN, so the later append \
             is invisible to it"
        );
    }

    /// A statement that would run for minutes, on a read whose caller leaves
    /// 200 ms in, ends within seconds as the caller's own interrupted SQL, and
    /// the read lets go of the instance: no read is left open on the store.
    #[test]
    fn a_read_whose_caller_left_is_interrupted_and_released() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tmpdir");
        let store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let read = store.begin_read().expect("read");
        let left = AtomicBool::new(false);
        let started = Instant::now();
        let answer = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                left.store(true, Ordering::Release);
            });
            read.run_until(
                "SELECT sum(hash(i)) FROM range(1000000000000) t(i)",
                &|| left.load(Ordering::Acquire),
            )
        })
        .expect("the rollback lane itself does not fail");
        let elapsed = started.elapsed();

        let error = answer.expect_err("an interrupted statement is the caller's failure");
        assert!(
            error.to_lowercase().contains("interrupt"),
            "the engine's interrupt words, verbatim: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "the statement ran {elapsed:?} after its caller left at 200 ms"
        );
        assert!(
            store.wait_for_reads(Duration::ZERO),
            "the interrupted read still holds the instance"
        );
        // The lane is whole after an interrupt: the next read answers.
        let next = store
            .begin_read()
            .expect("read")
            .run("SELECT 42")
            .expect("lane");
        assert_eq!(next.expect("rows").1, vec![vec![serde_json::json!(42)]]);
    }

    /// A watched body that panics unwinds out of the watch: the watcher ends
    /// with it, so the scope returns and the request thread's unwind frees
    /// what it holds (review finding on PR #442). Without the drop guard the
    /// scope waits on a watcher that never sees `done`, and this test hangs —
    /// so it runs the watch on its own thread and fails at a bound instead.
    #[test]
    fn a_watched_body_that_panics_ends_its_watcher() {
        use std::time::Duration;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let unwound = std::panic::catch_unwind(|| {
                watched(&|| false, &|| (), || -> u8 { panic!("the body panicked") })
            });
            let _ = tx.send(unwound.is_err());
        });
        let panicked = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the watch never returned after its body panicked");
        assert!(panicked, "the body's panic reached the caller");
    }

    /// The control: a caller that stays gets its answer.
    #[test]
    fn a_read_whose_caller_stays_is_answered() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let answer = store
            .begin_read()
            .expect("read")
            .run_until("SELECT 42", &|| false)
            .expect("lane");
        assert_eq!(answer.expect("rows").1, vec![vec![serde_json::json!(42)]]);
    }

    /// The property that un-serializes `sql`: a live read borrows nothing from
    /// the store, so the store is free the instant the caller lets go of it.
    ///
    /// This is the serve shape (`registry::sql_op::serve`) in miniature —
    /// lock, sync, `begin_read`, RELEASE, then run — and it is asserted
    /// structurally rather than by wall clock, so it cannot pass on a fast box
    /// and fail on a slow one.
    ///
    /// The cross-thread, wall-clock form lives one layer up, in `registry`'s
    /// `sql_op` E2E gates, where it is asserted over two REAL connections
    /// against a running daemon — the shape the defect actually took. A
    /// threaded copy here bought no coverage this test does not already give
    /// and cost minutes of every suite run: occupying a store from another
    /// thread needs a deliberately-slow recursive CTE, and `DuckDB` charges far
    /// more for one than its row count suggests.
    #[test]
    fn a_read_in_flight_does_not_hold_the_store() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let store = Mutex::new(SqlStore::open(&tmp_store(&dir)).expect("open"));

        let read = {
            let mut guard = store.lock().expect("lock");
            sync_ambient(&mut guard, &fixture_v1(), "b3b:v1").expect("cold");
            guard.begin_read().expect("read")
        };

        // The read outlives the guard and the store is uncontended while it is
        // alive — which is exactly what a sibling seat needs to be true.
        let sibling = store
            .try_lock()
            .expect("an open read must not hold the store: a sibling's sql would convoy behind it");
        drop(sibling);

        // And it still answers correctly after the store has moved on.
        assert_eq!(count_docs(read), 3, "the read still serves its snapshot");
    }

    /// The card page at its `i`-th edit: four frontmatter rows a version.
    fn card(i: usize) -> Arc<model::Document> {
        let raw = format!(
            "---\ntype: task\nstatus: s{i}\nowner: w1\nsession: s\n---\n# C\nbody [[a]] v{i}\n"
        );
        Arc::new(model::build(raw.clone(), syntax::parse(&raw)))
    }

    /// `fixture_v1` with its card edited `edits` times, each edit its own
    /// append: a history `edits + 1` card versions deep. The last fingerprint
    /// is `b3b:v{edits}`.
    fn churned(store: &mut SqlStore, edits: usize) -> model::Docs {
        let mut docs = fixture_v1();
        sync_ambient(store, &docs, "b3b:v0").expect("cold");
        for i in 1..=edits {
            docs.insert("cards/c.md".to_owned(), card(i));
            sync_ambient(store, &docs, &format!("b3b:v{i}")).expect("append");
        }
        docs
    }

    /// `(hist.frontmatter, main.frontmatter)` rows.
    fn frontmatter_rows(conn: &Connection) -> (i64, i64) {
        conn.query_row(
            "SELECT (SELECT count(*) FROM hist.frontmatter), (SELECT count(*) FROM frontmatter)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("count")
    }

    /// A cold build of `docs` at `fingerprint` in a directory of its own
    /// beside `dir`'s store, closed — what a compaction swaps in.
    fn rebuilt(dir: &tempfile::TempDir, docs: &model::Docs, fingerprint: &str) -> PathBuf {
        let side = dir.path().join("sql-compact");
        std::fs::create_dir_all(&side).expect("side dir");
        let file = side.join(SQL_CACHE_FILENAME);
        let mut built = SqlStore::open(&file).expect("open the rebuild");
        sync_ambient(&mut built, docs, fingerprint).expect("cold build");
        drop(built);
        file
    }

    /// § History compaction: the swapped-in rebuild answers every latest
    /// view with exactly the rows the old file answered, keeps only the
    /// latest version of each page, and appends on like any cache.
    #[test]
    fn a_swapped_in_rebuild_answers_every_latest_view_identically_without_the_history() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let mut docs = churned(&mut store, 6);
        let before = surface_digests(store.connection());
        let (hist, live) = frontmatter_rows(store.connection());
        assert!(
            hist >= 2 * live,
            "the fixture has history: {hist} for {live}"
        );

        let built = rebuilt(&dir, &docs, "b3b:v6");
        store.swap_in(&built).expect("swap");

        assert_eq!(
            surface_digests(store.connection()),
            before,
            "every latest view answers the same rows from the rebuilt file"
        );
        assert_eq!(
            frontmatter_rows(store.connection()),
            (live, live),
            "the history is gone, the live rows are not"
        );
        assert_eq!(store.pin().expect("pin").expect("pinned").generation, 1);
        assert!(!built.exists(), "the rebuild was renamed, not copied");

        docs.insert("cards/c.md".to_owned(), card(7));
        let counts = sync_ambient(&mut store, &docs, "b3b:v7").expect("append");
        assert_eq!((counts.generation, counts.changed), (2, 1));
        assert_surface_matches_fresh(&store, &docs);
    }

    #[test]
    fn snapshot_reader_follows_compaction_and_pins_its_own_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SqlStore::open(&tmp_store(&dir)).unwrap();
        let docs = churned(&mut store, 6);
        let built = rebuilt(&dir, &docs, "b3b:v6");
        let snapshots = store.snapshot_reader().unwrap();
        let shared = Arc::new(Mutex::new(store));
        let mut writer = shared.lock().unwrap();
        let read = snapshots.begin(&shared, None).unwrap().unwrap();
        assert_eq!(read.fingerprint(), "b3b:v6");
        assert_eq!(read.pinned_gen(), 7);
        assert!(matches!(writer.swap_in(&built), Err(ViewError::Busy(_))));
        drop(read);
        writer.swap_in(&built).unwrap();
        let read = snapshots.begin(&shared, None).unwrap().unwrap();
        assert_eq!(read.fingerprint(), "b3b:v6");
        assert_eq!(read.pinned_gen(), 1);
    }

    /// § History compaction: a read open on the old instance holds the swap
    /// off and keeps answering from the old file whole; the swap lands once
    /// it ends.
    #[test]
    fn a_read_open_holds_the_swap_off_and_answers_from_the_old_file_whole() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let docs = churned(&mut store, 6);
        let (hist, live) = frontmatter_rows(store.connection());
        let built = rebuilt(&dir, &docs, "b3b:v6");

        let read = store.begin_read().expect("read");
        assert!(!store.wait_for_reads(Duration::from_millis(20)));
        assert!(
            matches!(store.swap_in(&built), Err(ViewError::Busy(_))),
            "the swap refuses while a read is open"
        );
        assert!(
            built.exists(),
            "a refused swap leaves the rebuild where it is"
        );
        let (_, rows) = read
            .run("SELECT count(*) FROM hist.frontmatter")
            .expect("run")
            .expect("query");
        assert_eq!(rows, vec![vec![Json::from(hist)]], "the old file, whole");

        assert!(store.wait_for_reads(Duration::ZERO));
        store
            .swap_in(&built)
            .expect("the swap lands once the read ended");
        assert_eq!(frontmatter_rows(store.connection()), (live, live));
    }

    /// § History compaction: a rebuild that is still open (its WAL beside
    /// it) is refused, and a rename that fails leaves the store to reopen
    /// its own file on the next sync — the old file serving, unchanged.
    #[test]
    fn a_rebuild_that_cannot_land_leaves_the_old_file_serving() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let docs = churned(&mut store, 6);
        let before = surface_digests(store.connection());
        let history = frontmatter_rows(store.connection());

        let side = dir.path().join("sql-compact");
        std::fs::create_dir_all(&side).expect("side dir");
        let file = side.join(SQL_CACHE_FILENAME);
        let mut open = SqlStore::open(&file).expect("open the rebuild");
        sync_ambient(&mut open, &docs, "b3b:v6").expect("cold build");
        assert!(wal_path(&file).exists(), "the open rebuild has its WAL");
        assert!(matches!(store.swap_in(&file), Err(ViewError::Busy(_))));
        assert_eq!(surface_digests(store.connection()), before);

        drop(open);
        std::fs::remove_file(&file).expect("the rebuild goes");
        assert!(matches!(store.swap_in(&file), Err(ViewError::Io(_))));
        assert_eq!(
            sync_ambient(&mut store, &docs, "b3b:v6").map(|c| c.generation),
            None,
            "the next sync reopens the old file at its pin"
        );
        assert_eq!(surface_digests(store.connection()), before);
        assert_eq!(frontmatter_rows(store.connection()), history);
    }

    /// § History compaction: a WAL the old instance's close left is never
    /// paired with the rebuild: the swap refuses, the rebuild stays where it
    /// is, and the next sync reopens the old file at its pin.
    #[test]
    fn a_wal_the_old_close_left_keeps_the_old_file() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        let docs = churned(&mut store, 6);
        let before = surface_digests(store.connection());
        let history = frontmatter_rows(store.connection());
        // Reopened clean, this instance has nothing to checkpoint, so its
        // close leaves alone whatever stands at the WAL's path.
        drop(store);
        let mut store = SqlStore::open(&file).expect("reopen");
        let built = rebuilt(&dir, &docs, "b3b:v6");
        std::fs::write(wal_path(&file), b"left by the close").expect("plant");

        assert!(matches!(store.swap_in(&built), Err(ViewError::Busy(_))));
        assert!(built.exists(), "the rebuild was not paired with that WAL");

        std::fs::remove_file(wal_path(&file)).expect("no WAL to replay here");
        assert_eq!(
            sync_ambient(&mut store, &docs, "b3b:v6").map(|c| c.generation),
            None,
            "the next sync reopens the old file at its pin"
        );
        assert_eq!(surface_digests(store.connection()), before);
        assert_eq!(frontmatter_rows(store.connection()), history);
    }

    /// A caller's GLOBAL `SET` is put back to the value the ENGINE set at
    /// open, and the restore does not depend on the store having been
    /// exclusive for the length of the query.
    ///
    /// The baseline is read at open, before any caller exists, so a `SET` in
    /// force on the instance can never be mistaken for an engine value and
    /// made permanent — which is what a per-call `before` snapshot would do
    /// the moment two reads overlap (card
    /// `sql-set-config-cross-caller-starvation`, re-opened by concurrency).
    ///
    /// **The caller's `SET` is issued on the base connection, and that is the
    /// whole arrangement.** [`SqlRead::run`] does statement, rollback and
    /// restore in ONE step, so two `begin_read`s alone can never leave one
    /// caller's value standing for the other to meet: the first read's
    /// restore has already put the engine's value back before the second read
    /// starts. Measured — with the caller's `SET` made through the lane, two
    /// mutations that swap [`SqlStore::baseline`] for a per-call snapshot (at
    /// `begin_read`, and again at `run`) BOTH leave this test green, so it
    /// could not fail for the reason it is named for. A `SET` standing on the
    /// shared instance is what a concurrent caller really presents, and it is
    /// the only arrangement in which a per-call `before` could capture it.
    #[test]
    fn the_restore_baseline_is_the_engines_values_not_a_concurrent_callers() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let engine_value = global_setting(&store, "memory_limit");

        // A read already in flight — the topology this repair makes possible.
        let in_flight = store.begin_read().expect("read");

        // A concurrent caller's GLOBAL `SET`, still standing because that
        // caller's own call has not reached its restore yet.
        store
            .connection()
            .execute_batch("SET memory_limit='123MB';")
            .expect("a concurrent caller's GLOBAL SET on the shared instance");
        assert_ne!(
            global_setting(&store, "memory_limit"),
            engine_value,
            "precondition: the caller's value, not the engine's, is the one \
             in force — without this the test cannot fail"
        );

        // A read opened AND run entirely under that value: both ends at which
        // a per-call `before` could be taken see the caller's value, and the
        // restore must still land on the ENGINE's.
        let overlapping = store.begin_read().expect("read");
        overlapping.run("SELECT 1").expect("lane").expect("select");
        assert_eq!(
            global_setting(&store, "memory_limit"),
            engine_value,
            "an overlapping read restored a concurrent caller's SET as if it \
             were the engine's value"
        );

        // And so must the one that was already in flight when it landed.
        in_flight.run("SELECT 1").expect("lane").expect("select");
        assert_eq!(
            global_setting(&store, "memory_limit"),
            engine_value,
            "a read in flight when a concurrent SET landed restored it too"
        );
    }

    /// Inject an impossible restore target without relying on caller SQL to
    /// damage an instance. This exercises the real restore failure result.
    fn inject_restore_failure(store: &mut SqlStore) {
        let broken = Arc::new(vec![(
            "write_buffer_row_group_count".to_owned(),
            "not-a-count".to_owned(),
        )]);
        *store.policy.baseline.lock().unwrap() = Arc::clone(&broken);
        store.baseline = broken;
    }

    #[test]
    fn failed_allocator_restore_retires_and_recovers_before_next_append() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let broken = Arc::new(vec![(
            "allocator_flush_threshold".to_owned(),
            "not-a-size".to_owned(),
        )]);
        *store.policy.baseline.lock().unwrap() = Arc::clone(&broken);
        store.baseline = broken;
        let error = store
            .query("SELECT 1")
            .expect_err("allocator maintenance restore must be checked");
        assert!(
            error.to_string().contains("allocator_flush_threshold"),
            "{error}"
        );
        assert!(store.begin_read().is_err(), "retired instance");
        assert_eq!(
            sync_ambient(&mut store, &fixture_v1(), "b3b:v2")
                .expect("recovered append")
                .generation,
            2
        );
        assert_eq!(global_setting(&store, "allocator_flush_threshold"), "0B");
    }

    #[test]
    fn failed_restore_is_reported_and_retires_outstanding_reads() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let outstanding = store.begin_read().expect("older read");
        inject_restore_failure(&mut store);

        let error = store
            .query("SELECT 1")
            .expect_err("failed restore must be reported");
        assert!(
            error.to_string().contains("write_buffer_row_group_count"),
            "{error}"
        );
        assert!(
            store.begin_read().is_err(),
            "retired instance must reject new reads"
        );
        assert!(
            outstanding.run("SELECT 1").is_err(),
            "already issued reads share retirement"
        );
    }

    #[test]
    fn failed_restore_next_append_reopens_with_writer_policy_and_keeps_history() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        inject_restore_failure(&mut store);
        let _ = store.query("SELECT 1");
        let changed = corpus(&[("new.md", "# New\nnew body after recovery\n")]);

        let counts = store
            .sync(
                &changed,
                &RootedCorpus::ambient(&changed),
                None,
                None,
                "b3b:v2",
                None,
            )
            .expect("retry reopens and appends")
            .expect("append");
        assert_eq!(
            counts.generation, 2,
            "reopening must retain the committed pin"
        );
        assert_eq!(global_setting(&store, "write_buffer_row_group_count"), "1");
        assert_eq!(
            store
                .baseline
                .iter()
                .find(|(name, _)| name == "write_buffer_row_group_count")
                .expect("writer baseline")
                .1,
            "1",
            "the failed instance was replaced"
        );
        assert_eq!(counts.added, 1);
        assert_eq!(counts.removed, 3);
        assert_surface_matches_fresh(&store, &changed);
    }

    /// The cache schema lands whole or not at all: a failure at its last
    /// statement leaves no table of it.
    #[test]
    fn a_failed_cache_schema_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_sql_cache(&dir.path().join("sql.duckdb")).unwrap();
        conn.execute_batch("CREATE TABLE main._meridian_view (taken INT)")
            .unwrap();
        init_cache_schema(&conn).expect_err("the last view's name is taken by a table");
        let made: i64 = conn
            .query_row(
                "SELECT count(*) FROM duckdb_tables() WHERE schema_name = 'hist'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(made, 0);
        conn.execute_batch("DROP TABLE main._meridian_view")
            .unwrap();
        init_cache_schema(&conn).expect("the connection is usable after the rollback");
    }

    #[test]
    fn append_checks_writer_policy_before_starting_transaction() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let docs = fixture_v1();
        // Direct fixture setup, outside the caller lane: the append boundary
        // must establish its required policy even if it finds prior drift.
        store
            .connection()
            .execute_batch("SET write_buffer_row_group_count=2")
            .expect("fixture");
        sync_ambient(&mut store, &docs, "b3b:v1").expect("cold");
        assert_eq!(global_setting(&store, "write_buffer_row_group_count"), "1");

        inject_restore_failure(&mut store);
        assert!(
            store
                .sync(
                    &docs,
                    &RootedCorpus::ambient(&docs),
                    None,
                    None,
                    "b3b:v2",
                    None
                )
                .is_err()
        );
        assert_eq!(store.pin().expect("pin").expect("committed").generation, 1);
        assert!(
            store.begin_read().is_err(),
            "failed precondition retires the instance"
        );
        assert_eq!(
            sync_ambient(&mut store, &docs, "b3b:v2")
                .expect("retry")
                .generation,
            2
        );
    }

    #[test]
    fn failed_restore_next_append_waits_for_outstanding_handles() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let outstanding = store.begin_read().expect("older read");
        inject_restore_failure(&mut store);
        let _ = store.query("SELECT 1");

        assert!(
            store
                .sync(
                    &fixture_v1(),
                    &RootedCorpus::ambient(&fixture_v1()),
                    None,
                    None,
                    "b3b:v2",
                    None
                )
                .is_err(),
            "must not append or reopen while an old instance handle exists"
        );
        assert_eq!(store.pin().expect("pin").expect("committed").generation, 1);
        drop(outstanding);
        assert_eq!(
            store
                .sync(
                    &fixture_v1(),
                    &RootedCorpus::ambient(&fixture_v1()),
                    None,
                    None,
                    "b3b:v2",
                    None
                )
                .expect("retry after release")
                .expect("append")
                .generation,
            2
        );
    }

    /// Retiring an instance while a connected read is executing must interrupt
    /// that read (whose result would be discarded at finish anyway) so the
    /// instance drains and reopens without a process restart.
    #[test]
    fn retiring_an_instance_interrupts_in_flight_read_and_allows_recovery() {
        const ENDLESS_SQL: &str = "SELECT sum(hash(i)) FROM range(1000000000000) t(i)";

        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(64 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let shared = Arc::new(Mutex::new(store));

        let read = {
            let guard = shared.lock().unwrap();
            guard
                .begin_held_read_for(&shared, Some(4242))
                .expect("begin")
        };
        // Open and never run: the retirement snapshot has a read to name
        // however soon the interrupted one ends.
        let idle = {
            let guard = shared.lock().unwrap();
            guard
                .begin_held_read_for(&shared, Some(4243))
                .expect("begin")
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let outcome = read.run(ENDLESS_SQL);
            let _ = done_tx.send(outcome);
        });
        let started = Instant::now();
        while !shared
            .lock()
            .unwrap()
            .policy
            .snapshot_reads()
            .iter()
            .any(|read| {
                read.peer_pid == Some(4242)
                    && read.query_hash.as_deref() == Some(query_hash(ENDLESS_SQL).as_str())
            })
        {
            assert!(
                started.elapsed() < Duration::from_mins(1),
                "the read never started its statement"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Give DuckDB time to enter execution on the reader thread.
        std::thread::sleep(Duration::from_millis(200));

        // Retire the instance via the real escalation-lower-failure path.
        let retire_snapshot = {
            let mut guard = shared.lock().unwrap();
            let raised = guard.raise_memory_limit(128 << 20, ()).expect("raise");
            KEEP_MEMORY_LIMIT.with(|keep| keep.set(true));
            drop(raised);
            KEEP_MEMORY_LIMIT.with(|keep| keep.set(false));
            guard.retirement_state().expect("retired state recorded")
        };
        assert!(
            retire_snapshot.reason.contains("memory_limit"),
            "reason: {:?}",
            retire_snapshot.reason
        );
        assert!(
            retire_snapshot
                .reads
                .iter()
                .any(|read| read.peer_pid == Some(4243)),
            "{:?}",
            retire_snapshot.reads
        );
        assert!(retire_snapshot.outstanding_handles >= 1);

        let reader_outcome = done_rx
            .recv_timeout(Duration::from_mins(1))
            .expect("in-flight read was not interrupted on instance retirement");
        reader.join().expect("reader thread");
        drop(idle);
        assert!(
            matches!(reader_outcome, Err(ViewError::Busy(_))),
            "interrupted read must report retryable retirement busy: {reader_outcome:?}"
        );

        let mut guard = shared.lock().unwrap();
        assert!(
            guard.wait_for_reads(Duration::from_secs(2)),
            "read handle must drop once interrupted"
        );
        guard.recover_retired().expect("retired instance reopens");
        assert!(!guard.is_retired());
        let (_, rows) = guard.query("SELECT 42").expect("lane").expect("rows");
        assert_eq!(rows, vec![vec![Json::from(42)]]);
    }

    #[test]
    fn retired_store_logs_retire_once_and_rate_limits_wait_logs() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let shared = Arc::new(Mutex::new(store));
        let outstanding = {
            let guard = shared.lock().unwrap();
            guard
                .begin_held_read_for(&shared, Some(9999))
                .expect("older read")
        };
        {
            let mut guard = shared.lock().unwrap();
            inject_restore_failure(&mut guard);
            let _ = guard.query("SELECT 1");

            let first = guard.take_retire_log().expect("first retire log fires");
            assert_eq!(first.outstanding_handles, 1);
            assert_eq!(first.reads.len(), 1);
            assert_eq!(first.reads[0].peer_pid, Some(9999));
            assert!(
                guard.take_retire_log().is_none(),
                "retire log fires at most once per retired instance"
            );

            let wait1 = guard
                .take_wait_log(Duration::from_secs(60))
                .expect("first wait log fires");
            assert_eq!(wait1.outstanding_handles, 1);
            assert!(
                guard.take_wait_log(Duration::from_secs(60)).is_none(),
                "wait log is rate-limited inside its interval"
            );
        }
        drop(outstanding);
        let mut guard = shared.lock().unwrap();
        guard.recover_retired().expect("recovers after drop");
    }

    #[test]
    fn caller_lane_accepts_multiple_harmless_statements() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let (_, rows) = store
            .query("SELECT 1; SELECT 2")
            .expect("lane")
            .expect("query");
        assert_eq!(rows, vec![vec![Json::from(2)]]);
    }

    /// One GLOBAL setting's live value, read on the store's own base
    /// connection so it is never the read lane's own answer about itself.
    fn global_setting(store: &SqlStore, name: &str) -> String {
        store
            .connection()
            .query_row(
                &format!("SELECT current_setting('{name}')::VARCHAR"),
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|e| panic!("setting {name}: {e}"))
    }

    /// PR #701 R4 P1 #1 (`store.rs:3021`): `replace_instance` must preserve the
    /// shared `ReadGate` across `recover_retired`, domain-version `recreate`,
    /// and `swap_in` so any `ReadDrainGuard` acquired beforehand continues to
    /// drain queued reads on the replaced bloated store.
    #[test]
    fn replace_instance_preserves_shared_read_gate_for_existing_drain_guards() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let docs = fixture_v1();
        let mut store = SqlStore::open_limited(&file, Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &docs, "b3a:v1");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        let gate_before = Arc::clone(&store.policy.read_gate);
        let drain_guard = store
            .fencer()
            .begin_read_drain()
            .expect("live fencer must yield ReadDrainGuard");

        // 1. recover_retired
        InstancePolicy::retire(&store.policy, "test retire before recover");
        store.recover_retired().expect("recover_retired");
        assert!(
            Arc::ptr_eq(&gate_before, &store.policy.read_gate),
            "recover_retired must preserve the shared ReadGate"
        );
        // Re-apply bloated serialization on the reopened instance and prove the
        // pre-existing ReadDrainGuard still aborts queued reads immediately.
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("re-tighten");
        assert!(store.serializes_reads());
        let read = store.begin_read().expect("begin_read on reopened store");
        let err = read
            .run("SELECT 1")
            .expect_err("existing ReadDrainGuard must abort read on replaced bloated store");
        assert!(
            matches!(err, ViewError::Busy(_)),
            "expected Busy(draining), got {err}"
        );

        // 2. domain-version recreate
        sync_ambient(&mut store, &docs, "b3b:v2");
        assert!(
            Arc::ptr_eq(&gate_before, &store.policy.read_gate),
            "domain-version recreate must preserve the shared ReadGate"
        );

        // 3. swap_in
        let built = rebuilt(&dir, &docs, "b3b:v2");
        store.swap_in(&built).expect("swap_in");
        assert!(
            Arc::ptr_eq(&gate_before, &store.policy.read_gate),
            "swap_in must preserve the shared ReadGate"
        );

        drop(drain_guard);
    }

    /// PR #701 R4 P1 #2 (`store.rs:4888-4890`): a fenced or replaced-inode
    /// `SqlStore` must refuse `checkpoint()` without touching or unlinking a
    /// replacement file's WAL by path.
    #[test]
    fn fenced_or_replaced_inode_store_refuses_checkpoint_without_unlinking_replacement_wal() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let docs = fixture_v1();

        let mut s1 = SqlStore::open(&file).expect("open s1");
        sync_ambient(&mut s1, &docs, "b3b:v1");
        assert!(!s1.is_clean_for_close());

        // Replace the file on disk with a fresh inode I2 + intact WAL carrying sentinel 99.
        std::fs::remove_file(&file).expect("unlink I1");
        let _ = std::fs::remove_file(wal_path(&file));
        {
            let mut s2 = SqlStore::open(&file).expect("open s2");
            s2.connection()
                .execute_batch(
                    "CREATE TABLE s2_wal_check (v BIGINT); INSERT INTO s2_wal_check VALUES (99);",
                )
                .expect("write s2 sentinel");
            s2.prepare_close_without_checkpoint()
                .expect("prepare_close_without_checkpoint");
        }
        assert!(
            wal_nonempty(&file),
            "replacement I2 must have non-empty WAL"
        );

        // Case A: unfenced s1 whose on-disk inode was replaced must refuse checkpoint.
        assert!(
            matches!(s1.checkpoint(), Err(ViewError::Busy(_))),
            "replaced-inode store must refuse checkpoint"
        );
        assert!(
            wal_nonempty(&file),
            "refused checkpoint on replaced-inode store must preserve I2 WAL"
        );

        // Case B: fenced s1 must also refuse checkpoint and preserve I2 WAL.
        s1.fencer().fence("drawer replaced");
        assert!(
            matches!(s1.checkpoint(), Err(ViewError::Busy(_))),
            "fenced store must refuse checkpoint"
        );
        assert!(
            wal_nonempty(&file),
            "refused checkpoint on fenced store must preserve I2 WAL"
        );

        drop(s1);
        let reopened = SqlStore::open(&file).expect("reopen replacement I2");
        let val: i64 = reopened
            .connection()
            .query_row("SELECT v FROM s2_wal_check", [], |r| r.get(0))
            .expect("replacement WAL sentinel must survive");
        assert_eq!(val, 99);
    }

    /// PR #701 R4 P1 #3 + P2 #3 (`store.rs:3470,3493,3635,4781`) + §8 neighbours:
    /// an unfenced store whose on-disk inode was replaced must refuse
    /// `recover_retired` (without running shutdown CHECKPOINT on old
    /// `self.conn`), domain-version `recreate`, `swap_in`,
    /// `try_cluster_frontmatter_best_effort`, and `append_batched` `COMMIT`,
    /// leaving the replacement file and WAL intact.
    #[test]
    fn replaced_inode_store_refuses_recover_retired_recreate_and_swap_in() {
        let docs = fixture_v1();
        let ambient = RootedCorpus::ambient(&docs);

        // Subcase A: recover_retired on retired unfenced store after inode replacement.
        {
            let dir = tempfile::tempdir().expect("tmpdir");
            let file = tmp_store(&dir);
            let mut s1 = SqlStore::open(&file).expect("open s1");
            sync_ambient(&mut s1, &docs, "b3b:v1");
            // Retire without `prepare_close_without_checkpoint()` (mirrors Raised::drop / restore_read).
            InstancePolicy::retire(&s1.policy, "test retire");

            std::fs::remove_file(&file).expect("unlink I1");
            let _ = std::fs::remove_file(wal_path(&file));
            {
                let mut s2 = SqlStore::open(&file).expect("open s2");
                s2.connection()
                    .execute_batch(
                        "CREATE TABLE s2_recover_check (v BIGINT); INSERT INTO s2_recover_check VALUES (77);",
                    )
                    .expect("write s2 sentinel");
                s2.prepare_close_without_checkpoint()
                    .expect("prepare_close_without_checkpoint");
            }
            assert!(wal_nonempty(&file));

            assert!(
                matches!(s1.recover_retired(), Err(ViewError::Busy(_))),
                "recover_retired must refuse when on-disk inode changed"
            );
            drop(s1);

            let reopened = SqlStore::open(&file).expect("reopen I2 after refused recover_retired");
            let val: i64 = reopened
                .connection()
                .query_row("SELECT v FROM s2_recover_check", [], |r| r.get(0))
                .expect("I2 WAL sentinel must survive refused recover_retired");
            assert_eq!(val, 77);
        }

        // Subcase B: domain-version recreate on unfenced store after inode replacement.
        {
            let dir = tempfile::tempdir().expect("tmpdir");
            let file = tmp_store(&dir);
            let mut s1 = SqlStore::open(&file).expect("open s1");
            sync_ambient(&mut s1, &docs, "b3a:v1");

            std::fs::remove_file(&file).expect("unlink I1");
            let _ = std::fs::remove_file(wal_path(&file));
            {
                let s2 = SqlStore::open(&file).expect("open s2");
                s2.connection()
                    .execute_batch(
                        "CREATE TABLE s2_recreate_check (v BIGINT); INSERT INTO s2_recreate_check VALUES (88);",
                    )
                    .expect("write s2 sentinel");
            }

            let err = s1
                .sync(&docs, &ambient, None, None, "b3b:v2", None)
                .expect_err("domain-version recreate must refuse when on-disk inode changed");
            assert!(
                matches!(err, ViewError::Busy(_)),
                "expected Busy, got {err}"
            );
            drop(s1);

            let reopened = SqlStore::open(&file).expect("reopen I2 after refused recreate");
            let val: i64 = reopened
                .connection()
                .query_row("SELECT v FROM s2_recreate_check", [], |r| r.get(0))
                .expect("I2 must survive refused domain-version recreate");
            assert_eq!(val, 88);
        }

        // Subcase C: swap_in on unfenced store after inode replacement.
        {
            let dir = tempfile::tempdir().expect("tmpdir");
            let file = tmp_store(&dir);
            let mut s1 = SqlStore::open(&file).expect("open s1");
            sync_ambient(&mut s1, &docs, "b3b:v1");
            let built = rebuilt(&dir, &docs, "b3b:v1");

            std::fs::remove_file(&file).expect("unlink I1");
            let _ = std::fs::remove_file(wal_path(&file));
            {
                let s2 = SqlStore::open(&file).expect("open s2");
                s2.connection()
                    .execute_batch(
                        "CREATE TABLE s2_swap_check (v BIGINT); INSERT INTO s2_swap_check VALUES (99);",
                    )
                    .expect("write s2 sentinel");
            }

            assert!(
                matches!(s1.swap_in(&built), Err(ViewError::Busy(_))),
                "swap_in must refuse when on-disk inode changed"
            );
            drop(s1);

            let reopened = SqlStore::open(&file).expect("reopen I2 after refused swap_in");
            let val: i64 = reopened
                .connection()
                .query_row("SELECT v FROM s2_swap_check", [], |r| r.get(0))
                .expect("I2 must survive refused swap_in");
            assert_eq!(val, 99);
        }
    }

    /// §8 neighbours: `try_cluster_frontmatter_best_effort` and
    /// `append_batched` `COMMIT` refuse when the on-disk inode changed,
    /// preserving the replacement file and WAL.
    #[test]
    fn replaced_inode_store_refuses_frontmatter_cluster_and_append_commit() {
        let docs = fixture_v1();
        let ambient = RootedCorpus::ambient(&docs);
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut s1 = SqlStore::open(&file).expect("open s1");
        sync_ambient(&mut s1, &docs, "b3b:v1");

        std::fs::remove_file(&file).expect("unlink I1");
        let _ = std::fs::remove_file(wal_path(&file));
        {
            let mut s2 = SqlStore::open(&file).expect("open s2");
            s2.connection()
                .execute_batch(
                    "CREATE TABLE s2_neighbour_check (v BIGINT); INSERT INTO s2_neighbour_check VALUES (55);",
                )
                .expect("write s2 sentinel");
            s2.prepare_close_without_checkpoint()
                .expect("prepare_close_without_checkpoint");
        }

        assert!(
            matches!(
                s1.try_cluster_frontmatter_best_effort(),
                Err(ViewError::Busy(_))
            ),
            "try_cluster_frontmatter_best_effort must refuse on replaced inode"
        );
        assert!(
            matches!(
                s1.sync(&docs, &ambient, None, None, "b3b:v2", None),
                Err(ViewError::Busy(_))
            ),
            "append_batched COMMIT must refuse on replaced inode"
        );
        drop(s1);

        let reopened = SqlStore::open(&file).expect("reopen I2 after refused neighbours");
        let val: i64 = reopened
            .connection()
            .query_row("SELECT v FROM s2_neighbour_check", [], |r| r.get(0))
            .expect("I2 WAL sentinel must survive refused neighbours");
        assert_eq!(val, 55);
    }

    /// PR #701 R5 P1 #1 (`store.rs:3869,3719`): if domain-version `Self::recreate`
    /// fails AFTER unlinking `&self.file` (leaving a new inode or absent file on
    /// disk), `opened_file_id` must not stay stuck on the dead inode and
    /// permanently wedge subsequent `recover_retired()` calls with `Busy`.
    #[test]
    fn failed_recreate_after_unlink_does_not_wedge_recover_retired() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let docs = fixture_v1();
        let ambient = RootedCorpus::ambient(&docs);

        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &docs, "b3a:v1");
        let old_id = store.file_identity().get();
        // Hold an open fd on the old inode so the filesystem cannot recycle its
        // inode number for the recreated file immediately after unlink.
        #[cfg(unix)]
        let _pin_old_inode = std::fs::File::open(&file).expect("pin old inode");

        // Force `Self::recreate` to fail inside `adopt_base` (`SET memory_limit='1KiB'`)
        // AFTER `Self::recreate` has already unlinked `old_id` and created a new inode.
        store.memory_limit = Some(1);
        let err = store
            .sync(&docs, &ambient, None, None, "b3b:v2", None)
            .expect_err("recreate with 1-byte memory_limit must fail");
        assert!(
            !matches!(err, ViewError::Busy(_)),
            "expected DuckDB memory_limit error, got {err}"
        );
        assert!(
            store.is_retired(),
            "failed domain recreate leaves store retired"
        );
        #[cfg(unix)]
        assert_ne!(
            sql_file_identity(&file),
            old_id,
            "Self::recreate unlinked old_id before failing"
        );

        // Once the transient failure condition clears, `recover_retired()` must
        // succeed instead of failing permanently with `Busy` (dead-inode wedge).
        store.memory_limit = None;
        store
            .recover_retired()
            .expect("recover_retired must not wedge after failed recreate");
        let _ = sync_ambient(&mut store, &docs, "b3b:v2");
        assert_eq!(
            store.pin().expect("pin").map(|p| p.fingerprint).as_deref(),
            Some("b3b:v2")
        );
    }

    /// PR #701 R7 P1 (`store.rs:3752`): when `recover_retired` enters
    /// `Self::recreate` (after unlinking the old inode) and `Self::recreate`
    /// fails with a memory-limit error, `opened_file_id` must still refresh to
    /// the recreated path instead of wedging subsequent `recover_retired` calls
    /// with `Busy`.
    #[test]
    fn recover_retired_recreate_oom_does_not_wedge_opened_file_id() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let docs = fixture_v1();

        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &docs, "b3b:v1");
        let old_id = store.file_identity().get();
        #[cfg(unix)]
        let _pin_old_inode = std::fs::File::open(&file).expect("pin old inode");

        // Drop `hist.pin` so `open_limited_with_max_threads` classifies the
        // file as `OpenSchema::Recreate` and enters `Self::recreate`, then fail
        // inside `Self::recreate` -> `adopt_base` with a 1-byte `memory_limit`.
        store
            .connection()
            .execute_batch("DROP TABLE hist.pin; CHECKPOINT;")
            .expect("drop hist.pin to trigger recreate");
        InstancePolicy::retire(&store.policy, "test retire before corrupt recreate");
        store.memory_limit = Some(1);
        let err = store
            .recover_retired()
            .expect_err("recreate under 1-byte memory_limit must fail");
        assert!(
            err.is_memory_limit(),
            "expected DuckDB memory_limit error, got {err}"
        );
        #[cfg(unix)]
        assert_ne!(
            sql_file_identity(&file),
            old_id,
            "Self::recreate unlinked old_id before failing with memory_limit"
        );

        store.memory_limit = None;
        store
            .recover_retired()
            .expect("recover_retired must not wedge after OOM inside Self::recreate");
    }

    /// PR #750 R1 P1 (`store.rs:3366,3777`): when `open_limited_with_max_threads_tracked`
    /// fails with a pre-open lock error or `remove_file` fails with non-`NotFound`,
    /// `ReopenPathState` stays `Unchanged` / `Unlinked` and never adopts a foreign
    /// inode.
    #[test]
    fn reopen_path_state_never_adopts_foreign_inode_on_pre_open_error() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let docs = fixture_v1();

        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &docs, "b3b:v1");
        let old_id = store.file_identity().get();
        #[cfg(unix)]
        let _pin_old_inode = std::fs::File::open(&file).expect("pin old inode");

        // Simulate a retired store whose own previous recreate left it in
        // `Unlinked` (`opened_file_id = None, unlinked_by_self = true`).
        InstancePolicy::retire(&store.policy, "test retire");
        store.apply_reopen_path_state(ReopenPathState::Unlinked);
        assert!(store.unlinked_by_self);
        assert_eq!(store.file_identity().get(), None);

        // Now a foreign owner replaces the file on disk (`I_foreign != old_id`).
        std::fs::remove_file(&file).expect("unlink old");
        let _ = std::fs::remove_file(wal_path(&file));
        let foreign = SqlStore::open(&file).expect("open foreign");
        let foreign_id = foreign.file_identity().get();
        #[cfg(unix)]
        assert_ne!(foreign_id, old_id);
        drop(foreign);

        // `recover_retired()` must refuse because `disk` is `Some(I_foreign)`
        // (not `None`), leaving `opened_file_id = None` and NOT adopting `I_foreign`.
        assert!(
            matches!(store.recover_retired(), Err(ViewError::Busy(_))),
            "unlinked_by_self store must refuse when a foreign inode stands at &self.file"
        );
        assert_eq!(
            store.file_identity().get(),
            None,
            "refused recover_retired must never adopt foreign inode"
        );
        // Also verify `ReopenPathState::Unchanged` leaves identity untouched.
        store.apply_reopen_path_state(ReopenPathState::Unchanged);
        assert_eq!(store.file_identity().get(), None);
        assert!(store.unlinked_by_self);
        let _ = foreign_id;
    }

    /// PR #750 R2 P1 #1 (`store.rs:3219-3222,5205-5206`): `ReopenPathState::Created(None)`
    /// must NEVER set `unlinked_by_self = true` (only `ReopenPathState::Unlinked` may).
    #[test]
    fn apply_reopen_path_state_created_none_keeps_unlinked_by_self_false() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        assert!(!store.unlinked_by_self);

        store.apply_reopen_path_state(ReopenPathState::Created(None));
        assert!(
            !store.unlinked_by_self,
            "ReopenPathState::Created(None) must keep unlinked_by_self == false"
        );
    }

    /// PR #750 R2 P1 #2 (`store.rs:3654-3658`) + R2 P2 advisory:
    /// (a) `recreate_tracked` must NEVER record `ReopenPathState::Created(_)` when
    /// `open_sql_cache` returns `Err` (even for a non-lock error while a foreign
    /// entry stands at `file`);
    /// (b) `open_limited_with_max_threads_tracked` leaves `ReopenPathState::Unchanged`
    /// when a foreign lock-holder returns `Conflicting lock`.
    #[test]
    fn recreate_tracked_failed_open_never_adopts_foreign_inode() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);

        // (a) Race a foreign directory creation against `recreate_tracked` so
        // `open_sql_cache` fails with a non-lock IO error while a foreign entry
        // stands at `file`. On a736ce57e, `recreate_tracked` stats `file`
        // unlocked on `Err` and spuriously records `Created(Some(dir_ino))`.
        let mut hit_open_err_with_foreign_entry = false;
        for _ in 0..40 {
            let _ = std::fs::remove_dir_all(&file);
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_file(wal_path(&file));
            let f_bg = file.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let racer = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let _ = std::fs::create_dir(&f_bg);
                    std::thread::yield_now();
                }
            });
            let mut path_state = ReopenPathState::Unchanged;
            let res = SqlStore::recreate_tracked(&file, None, None, &mut path_state);
            stop.store(true, Ordering::Relaxed);
            racer.join().unwrap();
            if let Err(ViewError::Duckdb(_)) = res
                && file.is_dir()
            {
                hit_open_err_with_foreign_entry = true;
                assert!(
                    !matches!(path_state, ReopenPathState::Created(_)),
                    "recreate_tracked must NEVER record Created(_) when open_sql_cache fails, got {path_state:?}"
                );
                break;
            }
            drop(res);
        }
        assert!(
            hit_open_err_with_foreign_entry,
            "expected to trigger non-lock open_sql_cache failure over racing foreign directory"
        );

        // (b) Existing valid file hitting pre-recreate `memory_limit` error in
        // `adopt_base` leaves `ReopenPathState::Unchanged` (never claims `Created`
        // or `Unlinked`).
        let _ = std::fs::remove_dir_all(&file);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(wal_path(&file));
        let seed = SqlStore::open(&file).expect("seed valid file");
        let seed_id = seed.file_identity().get();
        drop(seed);
        let mut oom_state = ReopenPathState::Unchanged;
        let oom_res =
            SqlStore::open_limited_with_max_threads_tracked(&file, Some(1), None, &mut oom_state);
        assert!(
            matches!(oom_res, Err(ref e) if e.is_memory_limit()),
            "expected memory_limit error on 1-byte limit, got {oom_res:?}"
        );
        assert!(
            matches!(oom_state, ReopenPathState::Unchanged),
            "pre-recreate OOM on existing file must keep ReopenPathState::Unchanged, got {oom_state:?}"
        );
        #[cfg(unix)]
        assert_eq!(sql_file_identity(&file), seed_id);
        let _ = seed_id;
    }
}

#[cfg(test)]
mod spill_tests {
    use super::tests::{fixture_v1, sync_ambient, tmp_store};
    use super::*;

    /// The spill-config lockout (card sql-spill-config-lockout): both
    /// profiles hold an ABSOLUTE drawer-derived `temp_directory` and a
    /// bounded `max_temp_directory_size` BEFORE the lock — the locked
    /// DEFAULTS were a loaded gun (488 MiB memory spills early; budget 90%
    /// of disk; path `.tmp` RELATIVE to the shell cwd; caller locked out).
    /// It `ENOSPC`ed a host: one query spilled >9 GiB into the seat's cwd.
    #[test]
    fn spill_config_is_absolute_and_bounded() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (_, rows) = store
            .query(
                "SELECT name, value FROM duckdb_settings() \
                 WHERE name IN ('temp_directory','max_temp_directory_size') \
                 ORDER BY name",
            )
            .expect("lane")
            .expect("readback");
        let value = |name: &str| -> String {
            rows.iter()
                .find(|r| r[0].as_str() == Some(name))
                .unwrap_or_else(|| panic!("setting {name} missing"))[1]
                .as_str()
                .expect("value")
                .to_owned()
        };
        let temp = value("temp_directory");
        assert!(
            temp.starts_with('/'),
            "temp_directory must be ABSOLUTE — a relative path spills into the shell cwd: {temp}"
        );
        assert!(
            temp.starts_with(dir.path().to_str().expect("utf8 dir")),
            "the spill dir derives from the drawer, never the cwd: {temp}"
        );
        let budget = value("max_temp_directory_size");
        assert!(
            !budget.contains('%'),
            "the spill budget must be a bounded size, never a %%-of-disk default: {budget}"
        );
    }

    /// One setting's live value on the store's own connection.
    fn setting(store: &SqlStore, name: &str) -> String {
        store
            .connection()
            // `::VARCHAR` because the boolean settings answer BOOLEAN, and one
            // reader for every setting is the point of this helper.
            .query_row(
                &format!("SELECT current_setting('{name}')::VARCHAR"),
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|e| panic!("setting {name}: {e}"))
    }

    /// The gate is in force on every store the moment it opens — no caller
    /// action, no first-query lazy path (card
    /// sql-extension-ddl-escapes-rollback-lane).
    #[test]
    fn the_extension_gate_is_in_force_at_open() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let store = SqlStore::open(&tmp_store(&dir)).expect("open");
        assert_eq!(
            setting(&store, "allow_community_extensions"),
            "false",
            "the door must be shut at open, not at first query"
        );
        // The gate lives inside DuckDB's signature branch
        // (extension_load.cpp:482-497), which only runs while this is false.
        // If a future change ever turns it on at open, the gate above becomes
        // decorative and nothing else would say so.
        assert_eq!(
            setting(&store, "allow_unsigned_extensions"),
            "false",
            "the gate's precondition: unsigned loading must stay off, or the \
             signature branch the gate lives in never runs"
        );
        // F4's ordering coupling, inverted into a guard: the broad knob
        // (enable_external_access) freezes temp_directory as it closes, this
        // one does not. If someone swaps the mechanism back, this fails.
        store
            .connection()
            .execute_batch("SET temp_directory='/tmp/mrd-gate-probe';")
            .expect("the gate must not freeze temp_directory (card sql-spill-config-lockout)");
    }

    /// The gate is one-way: a caller cannot re-open the door it found shut.
    /// `DuckDB` refuses the loosening `SET` itself, which is what makes a
    /// runtime gate as strong as an open-time one.
    #[test]
    fn a_caller_cannot_reopen_the_extension_gate() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let refusal = store
            .query("SET allow_community_extensions=true")
            .expect("lane")
            .expect_err("loosening refuses");
        assert!(
            refusal.contains("Cannot change allow_community_extensions"),
            "the refusal is DuckDB's own one-way rule: {refusal}"
        );
        assert_eq!(
            setting(&store, "allow_community_extensions"),
            "false",
            "the door is still shut after the attempt"
        );
    }

    /// `DuckDB` blames `allow_unsigned_extensions` for a gate the caller never
    /// touched, so the teaching has to say which door it actually hit. The
    /// input is `DuckDB` v1.5.4's verbatim message, captured 2026-08-23 — this
    /// test is what tells us upstream reworded it.
    #[test]
    fn the_community_gate_refusal_teaches_which_door() {
        let verbatim = "IO Error: Extension \"/home/x/.duckdb/extensions/v1.5.4/linux_amd64/\
                        duckpgq.duckdb_extension\" could not be loaded because its signature is \
                        either missing or invalid and unsigned extensions are disabled by \
                        configuration (allow_unsigned_extensions)";
        let taught = teach(verbatim);
        assert!(
            taught.starts_with(verbatim),
            "DuckDB's own words survive first: {taught}"
        );
        assert!(
            taught.contains("Neither shut door is the knob that message names"),
            "the caller is not sent hunting the wrong setting: {taught}"
        );
        // r2 F-D: this message is DuckDB's for ANY extension failing the
        // signature check, including a caller's own unsigned local build —
        // which is not a community extension. The teaching must name both
        // doors, or it tells that caller something false about their own.
        assert!(
            taught.contains("UNSIGNED local build") && taught.contains("COMMUNITY extension"),
            "both shut doors are named, not just ours: {taught}"
        );
        assert!(
            taught.contains("OUTSIDE your statement's transaction"),
            "the refusal teaches WHY: {taught}"
        );
        // F2: the sentence must describe the GATE, never what this process
        // happened to load — a capability claim built from a constant is false
        // on any host that does not have the extension.
        assert!(
            taught.contains("core extensions are not gated"),
            "and what is NOT taken away: {taught}"
        );
        assert!(
            !taught.contains("Loaded at open"),
            "no capability claim the process cannot back: {taught}"
        );
    }

    /// The card's leak at its door. Best-effort by construction: `DuckDB`
    /// checks the extension FILE before the community flag, so a host without
    /// duckpgq installed answers `not found` instead of the gate's words. The
    /// assertion that holds on every host is the one that matters — the load
    /// never SUCCEEDS, and no side table is left behind.
    #[test]
    fn a_caller_cannot_load_a_community_extension() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let refusal = store
            .query("LOAD duckpgq")
            .expect("lane")
            .expect_err("a community extension never loads through this lane");
        if refusal.contains("signature is either missing or invalid") {
            // This host HAS duckpgq, so the gate — not a missing file — is what
            // refused, and the teaching must ride.
            assert!(
                refusal.contains("Neither shut door is the knob that message names"),
                "this host HAS duckpgq, so the teaching must ride: {refusal}"
            );
            assert!(
                refusal.contains("allow_community_extensions=false"),
                "and it must name OUR door specifically: {refusal}"
            );
        }

        let leaked: i64 = store
            .connection()
            .query_row(
                "SELECT count(*)::BIGINT FROM duckdb_tables() \
                 WHERE table_name = '__duckpgq_internal'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(leaked, 0, "the drawer holds no extension side table");
    }

    /// F3, by mechanism rather than by name: the invariant the card is
    /// actually about — **a caller query leaves the drawer's catalog exactly as
    /// it found it.**
    ///
    /// **What it does and does not guard, because an earlier version of this
    /// comment overclaimed and review r2 (F-A) caught it.** The first draft
    /// said "THIS catches whatever the next duckpgq turns out to be" while the
    /// statement list held no `CREATE PROPERTY GRAPH` at all — so deleting
    /// [`apply_extension_gate`] left it green on every host, and it was a
    /// rollback test wearing a gate test's label. The leaking statement is now
    /// in the list, in the single-statement form the lane actually runs
    /// (`run_query` prepares one statement), which the reviewer measured to
    /// leak `sql.main.__duckpgq_internal` through `BEGIN … ROLLBACK` with the
    /// gate open.
    ///
    /// So: on a host that HAS duckpgq this fails if the gate is removed. On a
    /// host without it (CI), that statement is a parser error and this degrades
    /// to what it always was — a rollback test. The gate's host-independent
    /// guards are [`the_extension_gate_is_in_force_at_open`] and
    /// [`a_caller_cannot_reopen_the_extension_gate`], which read a setting
    /// whose `DefaultValue` is `"true"`; do not let this test be counted twice.
    ///
    /// **Verified by mutation, not asserted** (on a duckpgq-stocked build):
    /// commenting out both `apply_extension_gate` call sites in
    /// [`SqlStore::open`] and [`SqlStore::recreate`] fails FOUR tests — this
    /// one, `the_extension_gate_is_in_force_at_open`,
    /// `a_caller_cannot_reopen_the_extension_gate` and
    /// `a_caller_cannot_load_a_community_extension` — while the two over-reach
    /// guards stay green, which is the correct signature (they guard the
    /// opposite failure). The claim in this comment is a measurement; if you
    /// change the statement list, re-run that mutation rather than trusting
    /// this paragraph.
    ///
    /// Schemas are snapshotted beside tables because `duckdb_tables()` cannot
    /// see an EMPTY schema — without that, the `CREATE SCHEMA` line below was
    /// unasserted (r2, same finding).
    #[test]
    fn a_caller_query_leaves_the_drawer_catalog_identical() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        // Tables AND schemas: duckdb_tables() cannot see an empty schema.
        let catalog = |s: &SqlStore| -> Vec<String> {
            let mut stmt = s
                .connection()
                .prepare(
                    "SELECT 'T ' || database_name || '.' || schema_name || '.' || table_name \
                       FROM duckdb_tables() \
                     UNION ALL \
                     SELECT 'S ' || database_name || '.' || schema_name FROM duckdb_schemas() \
                     ORDER BY 1",
                )
                .expect("prepare");
            stmt.query_map([], |r| r.get::<_, String>(0))
                .expect("query")
                .collect::<Result<Vec<_>, _>>()
                .expect("rows")
        };

        let before = catalog(&store);
        assert!(!before.is_empty(), "the fixture built a catalog to compare");

        // Everything a caller can throw at it: the extension door, the LEAKING
        // STATEMENT ITSELF (single-statement, as the lane runs it — this is the
        // one that would move the snapshot if the gate were gone), ordinary
        // DDL, DML, and a plain read.
        for statement in [
            "LOAD duckpgq",
            "CREATE PROPERTY GRAPH g VERTEX TABLES (doc)",
            "CREATE OR REPLACE TABLE n AS SELECT path AS id FROM doc",
            "CREATE SCHEMA IF NOT EXISTS sneaky",
            "UPDATE hist.doc SET bytes = 0",
            "SELECT count(*) FROM doc",
        ] {
            let _ = store.query(statement).expect("lane");
        }

        assert_eq!(
            before,
            catalog(&store),
            "a caller query changed the drawer's catalog — that is the whole defect"
        );
    }

    /// The gate must NOT reach past third-party extension code. The NO-SANDBOX
    /// ruling accepted the caller's own file reach — `registry`'s
    /// `sql_lifecycle_over_the_wire` asserts `read_csv('/etc/hosts')` answers
    /// rows — and an earlier draft of this gate broke exactly that by shutting
    /// `enable_external_access`. This is that regression, nailed down on the
    /// write side too, where it is cheap to observe.
    #[test]
    fn the_gate_leaves_external_file_access_alone() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let out = dir.path().join("caller-owned.csv");
        store
            .query(&format!(
                "COPY (SELECT 1 AS a) TO '{}' (FORMAT CSV)",
                out.display()
            ))
            .expect("lane")
            .expect("the caller's own reach is the accepted posture, not this card's defect");
        assert!(
            out.exists(),
            "the write happened: {} — if this fails, the gate over-reached again",
            out.display()
        );
    }

    /// The gate closes the lane to extension code, not to the caller's own
    /// reads: an ordinary projection query is untouched by it.
    #[test]
    fn the_gate_leaves_the_projection_readable() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (_, rows) = store
            .query("SELECT count(*)::BIGINT FROM doc")
            .expect("lane")
            .expect("the projection still answers");
        assert!(
            rows[0][0].as_i64().unwrap_or(0) > 0,
            "the fixture's docs project"
        );
    }

    /// The containment is plain config, not a lock (NO-SANDBOX ruling): a
    /// caller's own `SET` through the query lane succeeds — nothing refuses,
    /// nothing is frozen. The extension gate does not change that: it shuts
    /// ONE door, it does not lock the configuration.
    #[test]
    fn spill_containment_is_plain_config_not_a_lock() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        store
            .query("SET memory_limit='1GB'")
            .expect("lane")
            .expect("configuration is not locked — a caller SET succeeds");
    }
}

/// Card `sql-set-config-cross-caller-starvation`: a caller's GLOBAL `SET`
/// governs its own call and nothing after it.
///
/// **These tests need TWO calls on ONE instance, never one connection.** A
/// single-connection assertion cannot see this defect at all: the leak IS the
/// second caller, and `SqlStore::query` makes a fresh `try_clone` per call —
/// which is exactly the shape the resident daemon serves (`registry`'s
/// `sql_op::serve` holds one `Arc<Mutex<SqlStore>>` per workspace for the
/// daemon's whole life).
#[cfg(test)]
mod config_scope_tests {
    use super::tests::{corpus, fixture_v1, open_settled, sync_ambient, tmp_store};
    use super::*;

    /// One setting as the NEXT caller would find it — through the query lane,
    /// so the reader is a different connection from the writer.
    pub(super) fn next_caller_sees(store: &SqlStore, name: &str) -> String {
        let (_, rows) = store
            .query(&format!("SELECT current_setting('{name}')::VARCHAR"))
            .expect("lane")
            .expect("readback");
        rows[0][0].as_str().expect("value").to_owned()
    }

    /// A store opened under a limit runs under it, and a caller's own `SET`
    /// lasts only that call (merkle-spec §6.4, the SQL memory policy).
    #[test]
    fn a_limited_store_keeps_its_memory_limit_past_a_callers_set() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        assert_eq!(next_caller_sees(&store, "memory_limit"), "256.0 MiB");
        store
            .query("SET memory_limit='1GB'")
            .expect("lane")
            .expect("the caller's own SET still succeeds");
        assert_eq!(
            next_caller_sees(&store, "memory_limit"),
            "256.0 MiB",
            "the caller's SET outlived its call"
        );
    }

    #[test]
    fn open_limited_with_max_threads_caps_threads_and_async_threads() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store =
            SqlStore::open_limited_with_max_threads(&tmp_store(&dir), Some(1 << 30), Some(2))
                .expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        assert!(store.threads() <= 2);
        assert_eq!(
            next_caller_sees(&store, "threads"),
            store.threads().to_string()
        );
        assert_eq!(
            next_caller_sees(&store, "async_threads"),
            store.threads().to_string()
        );
        // Preserved across retirement recovery.
        InstancePolicy::retire(&store.policy, "test retire");
        store.recover_retired().expect("recover retired");
        assert!(store.threads() <= 2);
        assert_eq!(
            next_caller_sees(&store, "threads"),
            store.threads().to_string()
        );
        assert_eq!(
            next_caller_sees(&store, "async_threads"),
            store.threads().to_string()
        );
        // Explicit checkpoint succeeds under the capped store.
        store.checkpoint().expect("checkpoint");
        // Zero cap clamps safely to 1 thread.
        let dir0 = tempfile::tempdir().expect("tmpdir0");
        let store0 =
            SqlStore::open_limited_with_max_threads(&tmp_store(&dir0), Some(1 << 30), Some(0))
                .expect("open");
        assert_eq!(store0.threads(), 1);
        assert_eq!(next_caller_sees(&store0, "threads"), "1");
        assert_eq!(next_caller_sees(&store0, "async_threads"), "1");
    }

    /// A store under L runs ⌊L / 128 MiB⌋ threads at most, never more than the
    /// process may run on, and a caller's `SET threads` lasts only that call
    /// (merkle-spec §6.4, the SQL memory policy).
    #[test]
    fn a_limited_store_runs_its_thread_count_past_a_callers_set() {
        let parallelism = std::thread::available_parallelism()
            .map_or(1, |n| u64::try_from(n.get()).expect("usize fits u64"));
        assert_eq!(sql_threads(Some(256 << 20)), parallelism.min(2));
        assert_eq!(sql_threads(Some(512 << 20)), parallelism.min(4));
        assert_eq!(sql_threads(Some(1 << 30)), parallelism.min(8));
        assert_eq!(
            sql_threads(Some(1 << 20)),
            1,
            "a tiny limit still runs one thread"
        );
        assert_eq!(sql_threads(None), parallelism);
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(512 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let steady = parallelism.min(4).to_string();
        assert_eq!(next_caller_sees(&store, "threads"), steady);
        assert_eq!(next_caller_sees(&store, "async_threads"), steady);
        store
            .query("SET threads=64; SET async_threads=64")
            .expect("lane")
            .expect("the caller's own SET still succeeds");
        assert_eq!(
            next_caller_sees(&store, "threads"),
            steady,
            "the caller's SET outlived its call"
        );
        assert_eq!(
            next_caller_sees(&store, "async_threads"),
            steady,
            "the caller's async_threads SET outlived its call"
        );
    }

    #[test]
    fn sql_threads_for_scales_down_with_oversized_body_text_row_groups() {
        let p = std::thread::available_parallelism()
            .map_or(1, |n| u64::try_from(n.get()).expect("usize fits u64"));
        // Clean and compacted caches (<= 64 MiB row groups) keep 128 MiB/thread.
        assert_eq!(sql_thread_memory_for(0), 128 << 20);
        assert_eq!(sql_thread_memory_for(17 << 20), 128 << 20);
        assert_eq!(sql_thread_memory_for(32 << 20), 128 << 20);
        assert_eq!(sql_thread_memory_for(64 << 20), 128 << 20);
        assert_eq!(sql_threads_for(Some(512 << 20), 17 << 20), p.min(4));
        assert_eq!(sql_threads_for(Some(1 << 30), 17 << 20), p.min(8));
        // Read serialization still engages above 32 MiB (64 MiB ZSTD buffer).
        assert!(!should_serialize_reads(Some(256 << 20), 32 << 20));
        assert!(should_serialize_reads(Some(256 << 20), 33 << 20));
        // 72 MiB -> 128 MiB ZSTD decompression -> 256 MiB/thread headroom.
        assert_eq!(sql_thread_memory_for(72 << 20), 256 << 20);
        assert_eq!(sql_threads_for(Some(256 << 20), 72 << 20), 1);
        assert_eq!(sql_threads_for(Some(1 << 30), 72 << 20), p.min(4));
        // 200 MiB -> 256 MiB ZSTD decompression -> 512 MiB/thread -> 2t at 1 GiB.
        assert_eq!(sql_threads_for(Some(1 << 30), 200 << 20), p.min(2));
        // 275 MiB (nyc-1 uncompacted) -> 512 MiB ZSTD decompression -> 1t at 1 GiB.
        assert_eq!(sql_threads_for(Some(1 << 30), 275 << 20), 1);
        // Never drops below 1 thread; unlimited stores keep full parallelism.
        assert_eq!(sql_threads_for(Some(256 << 20), u64::MAX), 1);
        assert_eq!(sql_threads_for(None, 275 << 20), p);
    }

    /// Build one generation of a hot document occupying a full 2,048-row
    /// `hist.body_text` group (~72 MiB uncompressed, ZSTD-compressible).
    fn bloated_generation_doc(gen_idx: usize, needle: Option<&str>) -> String {
        use std::fmt::Write as _;
        let pad_block = "abcdefgh1234567\n".repeat(65_536); // 1 MiB
        let mut doc = String::with_capacity(73 * 1024 * 1024);
        for i in 0..72 {
            let _ = writeln!(doc, "## b{gen_idx}_{i}");
            let _ = writeln!(doc, "gen={gen_idx} chunk={i}");
            if i == 0
                && let Some(tag) = needle
            {
                let _ = writeln!(doc, "{tag}");
            }
            doc.push_str(&pad_block);
        }
        for i in 0..1_976 {
            let _ = writeln!(doc, "## p{gen_idx}_{i}");
            let _ = writeln!(doc, "g{gen_idx}p{i}");
        }
        doc
    }

    /// Red before / green after for nyc-1's `DuckDB` 2.0 ZSTD decompression OOM:
    /// a cache whose `hist.body_text` packs 72 MiB into each 2,048-row group
    /// OOMs on a `zt-words`-shaped `contains`-OR + `regexp_matches` query at
    /// the old 64 MiB/thread setting (4 threads under 256 MiB), and succeeds
    /// both live after append and after reopen once threads are bounded by the
    /// largest row group's decompression headroom.
    #[test]
    fn oversized_body_text_row_group_bounds_threads_and_avoids_oom() {
        const LIMIT: u64 = 256 << 20;
        const QUERY: &str = "SELECT path FROM body \
            WHERE (contains(text, 'needle_alpha_match') OR contains(text, 'needle_beta_nomatch')) \
              AND regexp_matches(text, 'needle_(alpha|beta)_match')";

        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(LIMIT)).expect("open");

        for g in 0..4 {
            let needle = (g == 3).then_some("needle_alpha_match");
            let raw = bloated_generation_doc(g, needle);
            let docs = corpus(&[("hot.md", &raw)]);
            sync_ambient(&mut store, &docs, &format!("b3b:g{g}")).expect("sync");
        }
        assert!(
            store.max_body_rg_bytes() >= 72 << 20,
            "expected >= 72 MiB row group, got {}",
            store.max_body_rg_bytes()
        );
        assert_eq!(next_caller_sees(&store, "threads"), "1");

        // Green live (after append tightened threads without reopen).
        let (_, rows) = store
            .query(QUERY)
            .expect("lane")
            .expect("live query passes");
        assert_eq!(rows, vec![vec![Json::from("hot.md")]]);

        // Reopen existing bloated file (day-0 nyc-1 rollout): adopt measures
        // row groups without decompressing body_text and sets threads=1.
        drop(store);
        let reopened = SqlStore::open_limited(&file, Some(LIMIT)).expect("reopen");
        assert!(reopened.max_body_rg_bytes() >= 72 << 20);
        assert_eq!(next_caller_sees(&reopened, "threads"), "1");

        // Red before: the old 64 MiB/thread setting (4 threads at 256 MiB)
        // OOMs on the same bloated file and query shape.
        let oom = reopened
            .query(&format!("SET threads=4; {QUERY}"))
            .expect("lane")
            .expect_err("4 threads at 256 MiB must OOM on 72 MiB ZSTD row groups");
        assert!(
            oom.contains("Out of Memory"),
            "expected DuckDB OOM under old thread count, got: {oom}"
        );
        // Caller's SET threads=4 must still restore back to 1.
        assert_eq!(next_caller_sees(&reopened, "threads"), "1");

        // Green after reopen: bounded threads answer without OOM, and
        // concurrent reads serialize instead of stacking client-thread ZSTD
        // decompression buffers past L (review-456 M1).
        assert!(reopened.serializes_reads());
        let (_, rows) = reopened
            .query(QUERY)
            .expect("lane")
            .expect("reopened query passes");
        assert_eq!(rows, vec![vec![Json::from("hot.md")]]);

        let reads: Vec<SqlRead> = (0..3)
            .map(|_| reopened.begin_read().expect("begin concurrent read"))
            .collect();
        std::thread::scope(|scope| {
            let handles: Vec<_> = reads
                .into_iter()
                .map(|read| {
                    scope.spawn(move || {
                        read.run(QUERY)
                            .expect("concurrent lane")
                            .expect("concurrent query passes without OOM")
                    })
                })
                .collect();
            for handle in handles {
                let (_, got) = handle.join().expect("reader thread");
                assert_eq!(got, vec![vec![Json::from("hot.md")]]);
            }
        });
    }

    /// Review-456 M2: a bulk append (`>= 2,048` rows) after a partial tail
    /// flushes optimistic physical row groups that straddle `rowid // 2048`.
    /// Both the live append tracker and the open-time `pragma_storage_info`
    /// probe must observe the real physical group (~40 MiB, > 32 MiB) rather
    /// than the ~20 MiB / ~20 MiB aligned-bucket split.
    #[test]
    fn misaligned_body_text_row_group_is_measured_and_bounded_live_and_on_reopen() {
        use std::fmt::Write as _;

        const LIMIT: u64 = 256 << 20;
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(LIMIT)).expect("open");
        assert!(!store.serializes_reads());

        // Gen 0: partial tail of 2,028 tiny chunks (leaves 20 slots before 2048).
        let mut tail_doc = String::new();
        for i in 0..2_028 {
            let _ = writeln!(tail_doc, "## t_{i}\nt{i}");
        }
        let docs0 = corpus(&[("tail.md", &tail_doc)]);
        sync_ambient(&mut store, &docs0, "b3b:tail").expect("sync tail");
        assert!(store.max_body_rg_bytes() < (1 << 20));
        assert!(!store.serializes_reads());

        // Gen 1: bulk append of 2,048 new chunks (40 x 1 MiB first, then 2,008
        // tiny). Under rowid // 2048 this splits 20 MiB + 20 MiB (<= 32 MiB,
        // falsely staying at 64 MiB/thread and unserialized); physically DuckDB
        // puts all 40 MiB in one optimistic 2,048-row group.
        let pad_block = "abcdefgh1234567\n".repeat(65_536); // 1 MiB
        let mut bulk_doc = String::with_capacity(42 * 1024 * 1024);
        for i in 0..40 {
            let _ = writeln!(bulk_doc, "## big_{i}\nchunk={i}");
            bulk_doc.push_str(&pad_block);
        }
        for i in 0..2_008 {
            let _ = writeln!(bulk_doc, "## pad_{i}\np{i}");
        }
        let docs1 = corpus(&[("tail.md", &tail_doc), ("bulk.md", &bulk_doc)]);
        sync_ambient(&mut store, &docs1, "b3b:bulk").expect("sync bulk");

        assert!(
            store.max_body_rg_bytes() >= 40 << 20,
            "live tracker must see full 40 MiB misaligned group, got {}",
            store.max_body_rg_bytes()
        );
        let p = std::thread::available_parallelism()
            .map_or(1, |n| u64::try_from(n.get()).expect("usize fits u64"));
        assert_eq!(
            next_caller_sees(&store, "threads"),
            p.min(2).to_string(),
            "40 MiB group -> 128 MiB/thread -> 2t at 256 MiB"
        );
        assert!(store.serializes_reads());

        // Reopen: compare `measure_body_text_rg` against an independent
        // cumulative `pragma_storage_info('hist.body_text')` query AND assert
        // directly that the reopened probe observes the full >= 40 MiB
        // misaligned group (`start` is row-group-relative in DuckDB, so
        // cumulative `sum(rg_cnt)` gives the absolute rowid range).
        drop(store);
        let reopened = SqlStore::open_limited(&file, Some(LIMIT)).expect("reopen");
        assert!(
            reopened.max_body_rg_bytes() >= 40 << 20,
            "reopened open-time probe must see full 40 MiB misaligned group, got {}",
            reopened.max_body_rg_bytes()
        );
        let (rg_count, expected_max): (i64, u64) = reopened
            .connection()
            .query_row(
                "WITH rg_sizes AS ( \
                     SELECT row_group_id::BIGINT AS row_group_id, \
                            max(start + count)::BIGINT AS rg_cnt \
                     FROM pragma_storage_info('hist.body_text') \
                     WHERE column_name = 'body_key' \
                     GROUP BY row_group_id \
                     HAVING max(start + count) > 0 \
                 ), \
                 bounds AS ( \
                     SELECT row_group_id, \
                            (sum(rg_cnt) OVER (ORDER BY row_group_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) - rg_cnt)::BIGINT AS rg_start, \
                            (sum(rg_cnt) OVER (ORDER BY row_group_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW))::BIGINT AS rg_end \
                     FROM rg_sizes \
                 ), \
                 per_rg AS ( \
                     SELECT b.row_group_id, sum(strlen(t.text))::UBIGINT AS rg_bytes \
                     FROM hist.body_text t \
                     JOIN bounds b ON t.rowid >= b.rg_start AND t.rowid < b.rg_end \
                     GROUP BY b.row_group_id \
                 ) \
                 SELECT count(*)::BIGINT, coalesce(max(rg_bytes), 0)::UBIGINT FROM per_rg",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("storage info");
        assert!(
            rg_count >= 2,
            "expected at least 2 physical row groups, got {rg_count}"
        );
        assert!(
            expected_max >= 40 << 20,
            "independent physical storage info must confirm >= 40 MiB group, got {expected_max}"
        );
        assert_eq!(
            reopened.max_body_rg_bytes(),
            expected_max,
            "open-time probe must match physical row groups from pragma_storage_info"
        );
        assert_eq!(
            next_caller_sees(&reopened, "threads"),
            sql_threads_for(Some(LIMIT), expected_max).to_string()
        );
        assert!(reopened.serializes_reads());
        assert_eq!(
            reopened.serializes_reads(),
            should_serialize_reads(Some(LIMIT), expected_max)
        );
    }

    /// Review-456 M3 & L4: a v17 file whose `hist.body` is corrupt/missing, or
    /// a foreign-version file, goes down the delete-and-recreate repair path
    /// instead of failing `open_limited` forever or silently falling back to
    /// `max_rg_bytes = 0`.
    #[test]
    fn corrupt_or_incomplete_body_tables_recreate_on_open_instead_of_failing() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        drop(store);

        // Case 1: pin is current CACHE_SCHEMA_VERSION, but hist.body is gone.
        {
            let raw = open_sql_cache(&file).expect("raw open");
            raw.execute_batch("DROP VIEW main.body; DROP TABLE hist.body;")
                .expect("corrupt schema");
        }
        let repaired = SqlStore::open_limited(&file, Some(256 << 20))
            .expect("incomplete v17 file must recreate cleanly");
        assert!(
            repaired.pin().expect("pin").is_none(),
            "recreated store starts empty"
        );
        drop(repaired);

        // Case 2: foreign schema version with unreadable body table must
        // recreate on the pin check without running the probe first.
        let mut store = SqlStore::open_limited(&file, Some(256 << 20)).expect("open2");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync2");
        drop(store);
        {
            let raw = open_sql_cache(&file).expect("raw open2");
            raw.execute_batch(
                "UPDATE hist.pin SET cache_schema_version = 1; \
                 DROP VIEW main.body; DROP TABLE hist.body;",
            )
            .expect("foreign pin");
        }
        let repaired = SqlStore::open_limited(&file, Some(256 << 20))
            .expect("foreign-version file must recreate cleanly");
        assert!(repaired.pin().expect("pin").is_none());
    }

    /// Review-456 L1: flag when per-thread headroom exceeds `memory_limit` and
    /// `sql_threads_for` clamps at 1 below `2 * next_pow2(rg)`.
    #[test]
    fn headroom_exceeds_limit_flags_clamped_caches() {
        assert!(headroom_exceeds_limit(Some(512 << 20), 275 << 20));
        assert!(!headroom_exceeds_limit(Some(1 << 30), 275 << 20));
        assert!(!headroom_exceeds_limit(None, 275 << 20));
        assert!(!headroom_exceeds_limit(Some(256 << 20), 72 << 20));
        assert!(headroom_exceeds_limit(Some(128 << 20), 72 << 20));
    }

    /// Review-456 L2: `tighten_threads_if_needed` patches ONLY `threads` and
    /// `worker_threads` in the restore baseline, so a concurrent caller's
    /// GLOBAL `SET` on another setting never leaks permanently into the
    /// baseline.
    #[test]
    fn tighten_threads_does_not_leak_concurrent_global_set_into_baseline() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        let orig_order = next_caller_sees(&store, "preserve_insertion_order");
        let flipped = if orig_order == "true" {
            "false"
        } else {
            "true"
        };

        // Simulate a concurrent caller flipping an unrelated GLOBAL setting
        // right before `tighten_threads_if_needed` runs.
        store
            .connection()
            .execute_batch(&format!("SET preserve_insertion_order={flipped};"))
            .expect("concurrent SET");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");

        // A subsequent read triggers `restore_read`, which must restore
        // `preserve_insertion_order` back to the open-time value while keeping
        // the tightened `threads=1`.
        assert_eq!(next_caller_sees(&store, "threads"), "1");
        assert_eq!(
            next_caller_sees(&store, "preserve_insertion_order"),
            orig_order,
            "concurrent caller's GLOBAL SET must not leak into steady baseline"
        );
    }

    /// Review-456 M1 cancellation: a read queued behind the bloated-cache
    /// execution gate exits promptly when `caller_left` triggers or the
    /// instance retires.
    #[test]
    fn queued_read_on_bloated_cache_honors_caller_left_and_retire() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        // Hold the single read slot directly, then verify a queued body-text
        // `run_until` aborts promptly when `gone` flips true.
        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire holder permit");
        let read1 = store.begin_read().expect("read1");
        let gone = Arc::new(AtomicBool::new(false));
        let gone_flag = Arc::clone(&gone);
        let t1 = std::thread::spawn(move || {
            read1.run_until("SELECT count(*) FROM main.body", &|| {
                gone_flag.load(Ordering::Acquire)
            })
        });
        std::thread::sleep(Duration::from_millis(80));
        gone.store(true, Ordering::Release);
        let res1 = t1
            .join()
            .expect("join1")
            .expect("lane ok")
            .expect_err("interrupted");
        assert!(res1.contains("Interrupt"), "expected interrupt, got {res1}");

        // Now verify retirement wakes a queued read immediately with Busy.
        let read2 = store.begin_read().expect("read2");
        let t2 = std::thread::spawn(move || read2.run("SELECT count(*) FROM main.body"));
        std::thread::sleep(Duration::from_millis(80));
        InstancePolicy::retire(&store.policy, "test retire");
        let err2 = t2.join().expect("join2").expect_err("retired must error");
        assert!(
            matches!(err2, ViewError::Busy(_)),
            "expected Busy, got {err2}"
        );
        drop(holder);
    }

    /// Review-458 M2: `wait_for_reads` (used by compaction `swap`) and
    /// `begin_read_drain` (used by handover `drain`) wake reads queued at the
    /// bloated-cache gate with `ViewError::Busy` so drain waits only for the
    /// executing read rather than the sum of queued statements.
    #[test]
    fn wait_for_reads_wakes_queued_reads_while_executing_read_finishes() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        // Simulate 1 active executing read (already holding the permit for
        // 150 ms while executing on its connection) plus 3 queued reads waiting
        // on the gate.
        let active_read = store.begin_read().expect("active read");
        let permit = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("active permit");
        let queued: Vec<_> = (0..3)
            .map(|_| {
                let read = store.begin_read().expect("queued read");
                std::thread::spawn(move || read.run("SELECT count(*) FROM main.body"))
            })
            .collect();
        std::thread::sleep(Duration::from_millis(80));

        // Let the executing read finish its statement after 150 ms while
        // `wait_for_reads` runs. Without draining queued reads, all 3 queued
        // reads would also have to acquire the permit and execute; with
        // draining, all 3 abort immediately with `ViewError::Busy`, the active
        // read is NOT interrupted, and `wait_for_reads` succeeds as soon as
        // the executing read drops.
        let started = Instant::now();
        let drained = std::thread::scope(|scope| {
            let releaser = scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let conn = active_read
                    .conn
                    .as_ref()
                    .expect("active read connection stays open");
                let (_, rows) = run_query_checked(conn, "SELECT 42", &|| false)
                    .expect("executing read must not be interrupted by drain");
                assert_eq!(rows, vec![vec![Json::from(42)]]);
                conn.execute_batch("ROLLBACK").expect("rollback");
                drop(permit);
                drop(active_read);
            });
            let ok = store.wait_for_reads(Duration::from_secs(2));
            releaser.join().expect("releaser");
            ok
        });
        assert!(drained, "drain must succeed once executing read ends");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "drain took {:?}, should track executing read only",
            started.elapsed()
        );
        for handle in queued {
            let err = handle
                .join()
                .expect("queued thread")
                .expect_err("queued read must abort with Busy");
            assert!(
                matches!(err, ViewError::Busy(_)),
                "expected Busy, got {err}"
            );
        }
        // Store stays live (not retired) and serves subsequent queries normally.
        assert!(!store.is_retired());
        let (_, rows) = store
            .query("SELECT 7")
            .expect("lane after drain")
            .expect("query after drain");
        assert_eq!(rows, vec![vec![Json::from(7)]]);
    }

    /// RED-FIRST (nyc1-sql-query-slow-burst): on a limited cache with an
    /// oversized `hist.body_text` row group (`> 32 MiB`), an active
    /// `hist.body_text` scan holding the single `ReadGate` permit must NOT
    /// block metadata queries (`doc`, `frontmatter`, `record`, `section`)
    /// whose `DuckDB` plans do not scan `hist.body_text`.
    #[test]
    fn bloated_cache_body_gate_does_not_block_metadata_queries() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire active body permit");

        let queries = [
            "SELECT count(*) FROM doc",
            "SELECT count(*) FROM frontmatter WHERE key = 'body_text'",
            "SELECT count(*) FROM record",
            "SELECT count(*) FROM section",
            "SELECT count(*) FROM link",
        ];
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handles: Vec<_> = (0..20)
            .map(|i| {
                let read = store.begin_read().expect("begin metadata read");
                let sql = queries[i % queries.len()];
                let tx = done_tx.clone();
                std::thread::spawn(move || {
                    let res = read.run(sql);
                    let _ = tx.send((i, res));
                })
            })
            .collect();
        drop(done_tx);

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut completed = 0usize;
        while completed < 20 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if let Ok((i, res)) = done_rx.recv_timeout(rem) {
                let (_, rows) = res
                    .unwrap_or_else(|e| panic!("metadata query {i} lane error: {e}"))
                    .unwrap_or_else(|e| panic!("metadata query {i} sql error: {e}"));
                assert_eq!(rows.len(), 1);
                completed += 1;
            } else {
                drop(holder);
                for h in handles {
                    let _ = h.join();
                }
                panic!("only {completed}/20 metadata queries completed while body permit was held");
            }
        }
        drop(holder);
        for h in handles {
            h.join().expect("join metadata worker");
        }
    }

    /// RED-FIRST (sql-oom-concurrent-nonbody-retry): concurrent non-body
    /// queries running outside the bloated-cache `hist.body_text` `ReadGate`
    /// share one finite `memory_limit`. A query that fits alone must not fail
    /// with OOM under concurrent bursts — after an OOM refusal, the lane must
    /// retry it once alone (serialized) and return the rows without raising
    /// the global `memory_limit`.
    #[test]
    fn concurrent_non_body_oom_retries_once_alone_and_succeeds() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(32 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        let log_sink = Arc::new(Mutex::new(Vec::new()));
        store.set_sql_log_sink(Arc::clone(&log_sink));

        let sql = "SELECT count(*), sum(length(s)) FROM ( \
                       SELECT i % 2 AS g, string_agg(repeat('x', 4096) || md5(i::VARCHAR), '') AS s \
                       FROM range(1800) t(i) CROSS JOIN (SELECT path FROM doc LIMIT 1) \
                       GROUP BY g \
                   )";
        let qhash = query_hash(sql);
        assert!(
            !explain_reads_body_text(&store.conn, sql),
            "test query must be non-body so it bypasses the bloated-cache body ReadGate"
        );

        // Baseline: fits alone under 32 MiB.
        let (_, solo_rows) = store
            .query(sql)
            .expect("solo lane")
            .expect("solo query must fit under 32 MiB");
        assert_eq!(solo_rows.len(), 1);

        // Concurrent burst: 6 non-body reads exceed 32 MiB when overlapping.
        let n = 6usize;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let read = store.begin_read().expect("begin read");
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let ledger = timing::op::begin();
                    b.wait();
                    let res = read.run(sql);
                    (res, ledger.render())
                })
            })
            .collect();

        let mut errors = Vec::new();
        let mut saw_retry_phase = false;
        for (i, h) in handles.into_iter().enumerate() {
            let (res, rendered) = h.join().expect("worker panicked");
            if rendered.contains("sql.oom_retry=") {
                saw_retry_phase = true;
            }
            match res.expect("lane ok") {
                Ok((_, rows)) => assert_eq!(rows, solo_rows),
                Err(msg) => errors.push((i, msg)),
            }
        }
        assert!(
            errors.is_empty(),
            "concurrent non-body queries must succeed via single serialized OOM retry; got {errors:?}"
        );
        assert_eq!(
            store.memory_limit(),
            Some(32 << 20),
            "steady memory_limit must not be raised globally"
        );
        assert!(!store.is_retired(), "store must stay live after OOM retry");
        let logs = log_sink.lock().unwrap().clone();
        assert!(
            saw_retry_phase
                && logs
                    .iter()
                    .any(|l| l.contains("sql-cache: query oom retry succeeded")
                        && l.contains(&format!("query_hash={qhash}"))
                        && l.contains("memory_limit=32MiB")),
            "expected at least one absorbed OOM retry log line & phase for {qhash}; logs={logs:#?}"
        );
    }

    /// Failed SQL statements (both unrecoverable OOM after 1 serialized retry
    /// and ordinary binder/catalog errors with no retry) must emit a diagnostic
    /// engine log line carrying `query_hash`, `error_kind`, concurrency, and
    /// `memory_limit` context.
    #[test]
    fn failed_sql_statements_emit_engine_log_and_oom_retries_at_most_once() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(32 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");

        let log_sink = Arc::new(Mutex::new(Vec::new()));
        store.set_sql_log_sink(Arc::clone(&log_sink));

        // 1. Always-OOM query: exceeds 32 MiB even alone -> retries ONCE, then fails & logs.
        let oom_sql = "SELECT length(string_agg(repeat('x', 4096) || md5(i::VARCHAR), '')) \
                       FROM range(4500) t(i) CROSS JOIN (SELECT path FROM doc LIMIT 1)";
        let oom_hash = query_hash(oom_sql);
        let ledger = timing::op::begin();
        let err = store
            .query(oom_sql)
            .expect("lane ok")
            .expect_err("query exceeding 32 MiB alone must return OOM error");
        let rendered = ledger.render();
        assert!(
            is_memory_limit_message(&err),
            "expected DuckDB OOM message, got: {err}"
        );
        assert!(
            rendered.contains("sql.oom_retry.err="),
            "expected exactly one recorded failed retry phase; phases={rendered}"
        );
        assert!(
            !rendered.contains("sql.oom_retry.err=x2") && !rendered.contains("x2"),
            "OOM retry must run at most once; phases={rendered}"
        );
        assert!(
            !store.is_retired(),
            "unrecoverable query OOM must not retire store"
        );
        drop(ledger);

        // 2. Non-OOM SQL error (catalog/binder): must NOT retry, must emit failed-SQL log.
        let bad_sql = "SELECT * FROM no_such_table_for_log_test";
        let bad_hash = query_hash(bad_sql);
        let bad_ledger = timing::op::begin();
        let bad_err = store
            .query(bad_sql)
            .expect("lane ok")
            .expect_err("missing table must return SQL error");
        let bad_rendered = bad_ledger.render();
        assert!(
            !bad_rendered.contains("sql.oom_retry"),
            "non-OOM error must not trigger OOM retry; phases={bad_rendered}"
        );
        assert!(bad_err.contains("no_such_table_for_log_test"), "{bad_err}");

        let logs = log_sink.lock().unwrap().clone();
        assert!(
            logs.iter().any(|l| l.contains("sql-cache: query failed")
                && l.contains(&format!("query_hash={oom_hash}"))
                && l.contains("error_kind=oom")
                && l.contains("memory_limit=32MiB")
                && l.contains("oom_retried=true")),
            "expected failed-SQL OOM log line for {oom_hash}; logs={logs:#?}"
        );
        assert!(
            logs.iter().any(|l| l.contains("sql-cache: query failed")
                && l.contains(&format!("query_hash={bad_hash}"))
                && l.contains("oom_retried=false")
                && l.contains("no_such_table_for_log_test")),
            "expected failed-SQL non-OOM log line for {bad_hash}; logs={logs:#?}"
        );
    }

    /// Compaction swap / handover drain (`ReadDrainGuard` / `wait_for_reads`)
    /// must immediately abort a queued exclusive OOM retry with `Draining`
    /// rather than deadlocking or waiting behind queued retries.
    #[test]
    fn wait_for_reads_wakes_queued_exclusive_oom_retry_on_drain() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(64 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");

        let active_read = store.begin_read().expect("active read");
        let permit = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || false)
            .expect("active non-body permit");

        let policy_for_waiter = Arc::clone(&store.policy);
        let waiter = std::thread::spawn(move || {
            InstancePolicy::acquire_exclusive_read_permit(&policy_for_waiter, &|| false).map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(60));

        let drained = std::thread::scope(|scope| {
            let releaser = scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                drop(permit);
                drop(active_read);
            });
            let ok = store.wait_for_reads(Duration::from_secs(2));
            releaser.join().expect("releaser");
            ok
        });
        assert!(drained, "drain must finish once active read drops");
        let abort = waiter
            .join()
            .expect("waiter")
            .expect_err("queued exclusive retry must abort");
        assert!(
            matches!(abort, ReadGateAbort::Draining),
            "expected ReadGateAbort::Draining, got {abort:?}"
        );
    }

    /// RED-FIRST (nyc1-sql-query-slow-burst): contending body-text queries
    /// (direct `hist.body_text`, `main.body`, view over `main.body`, macro
    /// over `main.body`) must still serialize one-at-a-time on a bloated cache
    /// and record `sql.read_gate.wait` on the op timing ledger.
    #[test]
    fn bloated_cache_body_gate_records_wait_phase_and_gates_views_and_macros() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store
            .conn
            .execute_batch(
                "CREATE VIEW main.v_body_alias AS SELECT path, text FROM main.body;
                 CREATE MACRO main.m_body_alias() AS TABLE SELECT path, text FROM main.body;",
            )
            .expect("create view and macro");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        for (label, sql, expect_sql_ok) in [
            ("main.body", "SELECT count(*) FROM main.body", true),
            (
                "view over body",
                "SELECT count(*) FROM main.v_body_alias",
                true,
            ),
            (
                "macro over body",
                "SELECT count(*) FROM main.m_body_alias()",
                true,
            ),
            (
                "hist.body_text",
                "SELECT text FROM hist.body_text LIMIT 1",
                true,
            ),
            (
                "scalar subquery over body_text",
                "SELECT (SELECT text FROM hist.body_text LIMIT 1)",
                true,
            ),
            (
                "dynamic query() over body_text",
                "SELECT * FROM query('SELECT text FROM hist.body_text LIMIT 1')",
                true,
            ),
            (
                "multi-statement fail-closed",
                "SELECT 1; SELECT text FROM hist.body_text LIMIT 1",
                true,
            ),
            ("PRAGMA fail-closed", "PRAGMA version", true),
            ("unparseable SQL fail-closed", "SELECT FROM ???", false),
        ] {
            let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
                .expect("acquire holder permit");
            let read = store.begin_read().expect("begin body read");
            let (tx, rx) = std::sync::mpsc::channel();
            let t = std::thread::spawn(move || {
                let ledger = timing::op::begin();
                let res = read.run(sql);
                let rendered = ledger.render();
                let _ = tx.send((res, rendered));
            });
            // Wait deterministically until the worker has finished EXPLAIN and
            // enqueued its FIFO waiter ticket behind `holder` (zero sleep flake).
            let enqueue_deadline = Instant::now() + Duration::from_secs(30);
            while store
                .policy
                .read_gate
                .state
                .lock()
                .unwrap()
                .waiters
                .is_empty()
            {
                assert!(
                    rx.try_recv().is_err(),
                    "{label} bypassed ReadGate while holder held the body permit"
                );
                assert!(
                    Instant::now() < enqueue_deadline,
                    "{label} never enqueued on ReadGate"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                rx.try_recv().is_err(),
                "{label} completed while holder still held the body permit"
            );
            drop(holder);
            let (res, rendered) = rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("{label} did not finish after holder released"));
            t.join().expect("join body waiter");
            let sql_res = res.unwrap_or_else(|e| panic!("{label} lane error: {e}"));
            if expect_sql_ok {
                sql_res.unwrap_or_else(|e| panic!("{label} sql error: {e}"));
            } else {
                assert!(sql_res.is_err(), "{label} should return SQL error");
            }
            assert!(
                rendered.contains("sql.read_gate.wait="),
                "{label} waited on ReadGate without recording sql.read_gate.wait: {rendered}"
            );
        }
    }

    /// FIFO fairness among queued body-text readers and drain barrier over
    /// both metadata and body-text readers on a bloated cache.
    #[test]
    fn bloated_cache_body_gate_fifo_and_drain_barrier() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        // 1. FIFO arrival ordering among 3 contending body-text waiters.
        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire holder permit");
        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let mut handles = Vec::new();
        for idx in 0..3usize {
            let policy = Arc::clone(&store.policy);
            let order = Arc::clone(&order);
            let expected_len = idx + 1;
            handles.push(std::thread::spawn(move || {
                let permit = InstancePolicy::acquire_read_permit(&policy, &|| false, || true)
                    .expect("fifo waiter permit");
                order.lock().unwrap().push(idx);
                std::thread::sleep(Duration::from_millis(20));
                drop(permit);
            }));
            // Wait until this waiter has enqueued its FIFO ticket before spawning the next.
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let queued = store.policy.read_gate.state.lock().unwrap().waiters.len();
                if queued >= expected_len {
                    break;
                }
                assert!(Instant::now() < deadline, "waiter {idx} never enqueued");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        drop(holder);
        for h in handles {
            h.join().expect("join fifo waiter");
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2]);

        // 2. ReadDrainGuard turns away BOTH metadata and body-text reads immediately.
        let drain = store.begin_read_drain();
        for (label, sql) in [
            ("metadata", "SELECT count(*) FROM doc"),
            ("body", "SELECT count(*) FROM main.body"),
        ] {
            let read = store.begin_read().expect("begin read during drain");
            let err = read
                .run(sql)
                .expect_err("drain guard must turn away every read");
            assert!(
                matches!(err, ViewError::Busy(_)),
                "{label}: expected Busy(draining), got {err}"
            );
        }
        drop(drain);

        // 3. Direct unit checks on explain_reads_body_text: single trailing ';'
        // is allowed; any remaining ';' (including inside strings or comments)
        // fails closed WITHOUT executing any statement during planning.
        assert!(!explain_reads_body_text(
            store.connection(),
            "SELECT count(*) FROM doc;"
        ));
        assert!(!explain_reads_body_text(
            store.connection(),
            "SELECT path FROM frontmatter WHERE value = 'body_text'"
        ));
        assert!(explain_reads_body_text(
            store.connection(),
            "SELECT path FROM frontmatter WHERE value = 'a;b'"
        ));
        assert!(explain_reads_body_text(
            store.connection(),
            "SELECT 1; SELECT 2"
        ));
        assert!(explain_reads_body_text(
            store.connection(),
            "SELECT 1; CREATE TEMP TABLE should_not_exist_during_explain (x INT)"
        ));
        let table_exists: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'should_not_exist_during_explain'",
                [],
                |r| r.get(0),
            )
            .expect("check temp table absence");
        assert_eq!(
            table_exists, 0,
            "explain_reads_body_text must never execute multi-statement SQL"
        );
    }

    /// RED-FIRST (PR #780 R1 P1-A): narrow gate-open prefilter (only SELECT /
    /// WITH / FROM / VALUES without internal ';' or 'pivot') and fail-closed
    /// on empty JSON plan `[]` and utility/config/DDL statements.
    #[test]
    fn r1_p1_a_narrow_gate_prefilter_and_nonempty_plan() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        let conn = store.connection();

        // Empty JSON plan [] and non-object entries must fail closed.
        assert!(
            json_plan_reads_body_text(&serde_json::json!([])),
            "empty JSON plan [] must fail closed (gated)"
        );
        assert!(
            json_plan_reads_body_text(&serde_json::json!([123])),
            "non-object JSON plan entry must fail closed (gated)"
        );

        // Non-query / config / utility / DDL / PIVOT statements must ALL be gated.
        for sql in [
            "SET threads = 8",
            "SET GLOBAL memory_limit = '2GB'",
            "RESET threads",
            "PRAGMA threads = 8",
            "CHECKPOINT",
            "CALL duckdb_tables()",
            "CREATE TEMP VIEW v_r1 AS SELECT 1",
            "DESCRIBE doc",
            "EXPLAIN SELECT 1",
            "PIVOT (SELECT path, bytes FROM doc) ON path",
            "SELECT * FROM (PIVOT doc ON path USING count(*))",
            "WITH p AS (PIVOT main.body ON path USING count(*)) SELECT * FROM p",
        ] {
            assert!(
                explain_reads_body_text(conn, sql),
                "statement must fail closed (gated): {sql}"
            );
        }

        // Narrow read-only metadata queries starting with SELECT / WITH / FROM /
        // VALUES (even after leading comments/whitespace) bypass the gate.
        for sql in [
            "SELECT count(*) FROM doc",
            "  -- lead comment\n/* nested /* block */ */ SELECT count(*) FROM doc;",
            "WITH c AS (SELECT path FROM doc) SELECT count(*) FROM c",
            "FROM doc SELECT count(*)",
            "VALUES (1), (2)",
        ] {
            assert!(
                !explain_reads_body_text(conn, sql),
                "metadata query should bypass body gate: {sql}"
            );
        }
    }

    /// RED-FIRST (PR #780 R1 P1-C): a panic in `stop()` while queued on the
    /// FIFO `ReadGate` must remove the waiter's ticket via RAII Drop and wake
    /// subsequent waiters instead of deadlocking permanently.
    #[test]
    fn r1_p1_c_fifo_ticket_guard_recovers_from_stop_panic() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());

        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire holder permit");

        // Waiter 1 enqueues its FIFO ticket, then panics inside `stop()` on
        // its loop check (call #3: #1 pre-plan, #2 post-plan, #3 inside loop).
        let policy1 = Arc::clone(&store.policy);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls1 = Arc::clone(&calls);
        let t1 = std::thread::spawn(move || {
            let _ = InstancePolicy::acquire_read_permit(
                &policy1,
                &|| {
                    assert!(
                        calls1.fetch_add(1, Ordering::AcqRel) < 2,
                        "simulated panic in stop()"
                    );
                    false
                },
                || true,
            );
        });
        assert!(t1.join().is_err(), "waiter 1 must have panicked");

        // Drop holder; waiter 2 MUST acquire the permit promptly (not deadlock
        // behind waiter 1's orphaned head ticket).
        drop(holder);
        let policy2 = Arc::clone(&store.policy);
        let (tx, rx) = std::sync::mpsc::channel();
        let t2 = std::thread::spawn(move || {
            let permit = InstancePolicy::acquire_read_permit(&policy2, &|| false, || true)
                .expect("waiter 2 must acquire permit");
            drop(permit);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("waiter 2 deadlocked behind panicked waiter 1's orphaned FIFO ticket");
        t2.join().expect("join waiter 2");
    }

    /// RED-FIRST (PR #780 R1 P1-D): `SqlOverlay` on a bloated cache bypasses
    /// `ReadGate` for metadata queries, gates `body` reads, honors drain for
    /// both, and a real `threads=1` bloated-cache body scan (no synthetic
    /// permit) never blocks concurrent metadata queries.
    #[test]
    fn r1_p1_d_overlay_and_real_threads1_body_scan_on_bloated_cache() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        let docs = fixture_v1();
        sync_ambient(&mut store, &docs, "b3b:v1").expect("sync");
        // 256 MiB row group under 256 MiB limit -> sql_thread_memory_for = 512 MiB -> threads = 1!
        store.body_text_rg.max_rg_bytes = 256 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");
        assert!(store.serializes_reads());
        assert_eq!(next_caller_sees(&store, "threads"), "1");

        // 1. SqlOverlay on a bloated cache: metadata bypasses, body is gated, drain blocks both.
        let read_ov = store.begin_read().expect("begin_read for overlay");
        let pending = BTreeMap::new();
        let ov_index = crate::corpus_index(&docs);
        let ov_corpus = model::RootedCorpus::ambient(&docs);
        let mut overlay = read_ov
            .open_overlay(&pending, &ov_index, &ov_corpus, None, None)
            .expect("open_overlay");
        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire holder permit");
        let (_, rows) = overlay
            .run_until("SELECT count(*) FROM doc", &|| false)
            .expect("overlay metadata lane")
            .expect("overlay metadata sql");
        assert_eq!(rows.len(), 1);
        drop(holder);

        let drain = store.begin_read_drain();
        let err = overlay
            .run_until("SELECT count(*) FROM doc", &|| false)
            .expect_err("drain must reject overlay metadata read");
        assert!(matches!(err, ViewError::Busy(_)));
        drop(drain);
        drop(overlay);

        // 2. Real threads=1 body scan (no synthetic permit!) running concurrently
        // with 20 metadata queries + a 2nd real body scan.
        let slow_body_sql = "SELECT count(*) FROM main.body b1, main.body b2, range(300000) r \
                             WHERE regexp_matches(b1.text, '.*') AND length(b2.text) + r.range >= 0";
        let body1 = store.begin_read().expect("body1");
        let (b1_tx, b1_rx) = std::sync::mpsc::channel();
        let t_b1 = std::thread::spawn(move || {
            let res = body1.run(slow_body_sql);
            let _ = b1_tx.send(res);
        });
        // Wait until the real body scan holds the gate (active == 1).
        let wait_active = Instant::now() + Duration::from_secs(5);
        while store.policy.read_gate.state.lock().unwrap().active == 0 {
            assert!(
                Instant::now() < wait_active,
                "real body scan never acquired ReadGate"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        // Launch a 2nd real body scan that must queue behind body1 and record sql.read_gate.wait.
        let body2 = store.begin_read().expect("body2");
        let (b2_tx, b2_rx) = std::sync::mpsc::channel();
        let t_b2 = std::thread::spawn(move || {
            let ledger = timing::op::begin();
            let res = body2.run("SELECT count(*) FROM main.body");
            let _ = b2_tx.send((res, ledger.render()));
        });

        // Simultaneously run 20 metadata queries while body1 is running on threads=1.
        let meta_handles: Vec<_> = (0..20)
            .map(|_| {
                let r = store.begin_read().expect("meta read");
                std::thread::spawn(move || {
                    let (_, rows) = r
                        .run("SELECT count(*) FROM doc")
                        .expect("meta lane")
                        .expect("meta sql");
                    assert_eq!(rows.len(), 1);
                })
            })
            .collect();
        for h in meta_handles {
            h.join().expect("meta worker must complete");
        }

        let b1_res = b1_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("body1 finish");
        b1_res.expect("body1 lane").expect("body1 sql");
        t_b1.join().expect("join body1");

        let (b2_res, b2_ledger) = b2_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("body2 finish");
        b2_res.expect("body2 lane").expect("body2 sql");
        t_b2.join().expect("join body2");
        assert!(
            b2_ledger.contains("sql.read_gate.wait="),
            "2nd real body scan must wait behind 1st and charge sql.read_gate.wait: {b2_ledger}"
        );
    }

    /// PR #780 R1 P1-B: `plan_reads_body_text_via_clone` registers the scratch
    /// connection in `InstancePolicy::reads` during `EXPLAIN` (and unregisters
    /// it on drop), and honors `retire()` / `stop()`.
    #[test]
    fn r1_p1_b_scratch_plan_registers_and_unregisters_with_policy() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");

        let read = store.begin_read().expect("begin_read");
        let reads_before = store.policy.reads.lock().unwrap().len();
        let saw_registered = Arc::new(AtomicBool::new(false));
        let saw_flag = Arc::clone(&saw_registered);
        let policy_probe = Arc::clone(&store.policy);
        ON_SCRATCH_PLAN_REGISTERED.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let during = policy_probe.reads.lock().unwrap().len();
                saw_flag.store(during == reads_before + 1, Ordering::Release);
            }));
        });
        let (_, rows) = read
            .run("SELECT count(*) FROM doc")
            .expect("lane ok")
            .expect("sql ok");
        assert_eq!(rows.len(), 1);
        assert!(
            saw_registered.load(Ordering::Acquire),
            "scratch planning connection must be registered in InstancePolicy::reads during EXPLAIN"
        );
        assert_eq!(
            store.policy.reads.lock().unwrap().len(),
            0,
            "scratch planning connection and read must both be unregistered after run"
        );

        // Also verify `stop()` true fails closed immediately without bypassing.
        let read2 = store.begin_read().expect("begin_read2");
        assert!(plan_reads_body_text_via_clone(
            &store.policy,
            read2.conn.as_ref().unwrap(),
            "SELECT count(*) FROM doc",
            &|| true,
        ));
        drop(read2);
    }

    /// PR #780 R1 P1-D (overlay body gate + failed pre-plan ROLLBACK -> spent):
    /// `SqlOverlay::run_until` gates `body` reads while a body permit is held,
    /// and marks the overlay `spent` if pre-plan `ROLLBACK` fails.
    #[test]
    fn r1_p1_d_overlay_gates_body_and_marks_spent_on_rollback_error() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        let docs = fixture_v1();
        sync_ambient(&mut store, &docs, "b3b:v1").expect("sync");
        store.body_text_rg.max_rg_bytes = 72 << 20;
        store.tighten_threads_if_needed(0).expect("tighten");

        let read_ov = store.begin_read().expect("begin_read");
        let pending = BTreeMap::new();
        let ov_index = crate::corpus_index(&docs);
        let ov_corpus = model::RootedCorpus::ambient(&docs);
        let mut overlay = read_ov
            .open_overlay(&pending, &ov_index, &ov_corpus, None, None)
            .expect("open_overlay");

        // Holding the body permit must block an overlay `body` read (verified
        // via caller_left interrupt while queued on ReadGate).
        let holder = InstancePolicy::acquire_read_permit(&store.policy, &|| false, || true)
            .expect("acquire holder permit");
        let gone = Arc::new(AtomicBool::new(false));
        let gone_flag = Arc::clone(&gone);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let res = overlay.run_until("SELECT count(*) FROM body", &|| {
                gone_flag.load(Ordering::Acquire)
            });
            let _ = tx.send((overlay, res));
        });
        let enqueue_deadline = Instant::now() + Duration::from_secs(5);
        while store
            .policy
            .read_gate
            .state
            .lock()
            .unwrap()
            .waiters
            .is_empty()
        {
            assert!(
                rx.try_recv().is_err(),
                "overlay body query must not bypass ReadGate"
            );
            assert!(
                Instant::now() < enqueue_deadline,
                "overlay body query never enqueued on ReadGate"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        gone.store(true, Ordering::Release);
        let (mut overlay, res) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overlay abort");
        t.join().expect("join overlay");
        let msg = res.expect("lane ok").expect_err("interrupted");
        assert!(msg.contains("Interrupt"), "expected interrupt, got {msg}");
        drop(holder);

        // Verify a failed pre-plan ROLLBACK marks overlay spent and refuses further use.
        overlay.force_preplan_rollback_fail_for_test();
        let err = overlay
            .run_until("SELECT count(*) FROM doc", &|| false)
            .expect_err("failed pre-plan ROLLBACK must return error");
        assert!(matches!(err, ViewError::Busy(_)));
        assert!(
            overlay.spent(),
            "failed pre-plan ROLLBACK must mark SqlOverlay spent"
        );
    }

    /// Review-458 L1: a transient non-corruption probe error (such as spill
    /// `ENOSPC` or an unrecognized error) during `open_limited` must NOT delete
    /// the valid cache; it keeps the file intact and opens conservatively at
    /// `threads = 1` with reads serialized.
    #[test]
    fn transient_probe_error_at_open_keeps_cache_and_gates_at_one_thread() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        let expected_pin = store.pin().expect("pin").expect("non-empty pin");
        drop(store);

        INJECT_PROBE_ERROR.with(|slot| slot.set(Some("IO Error: No space left on device")));
        let reopened = SqlStore::open_limited(&file, Some(256 << 20))
            .expect("transient IO probe error must open conservatively");
        assert_eq!(
            reopened.pin().expect("pin").map(|p| p.fingerprint),
            Some(expected_pin.fingerprint),
            "transient probe error must NOT delete and recreate the cache"
        );
        assert_eq!(next_caller_sees(&reopened, "threads"), "1");
        assert!(reopened.serializes_reads());
        let (_, rows) = reopened
            .query("SELECT count(*) FROM doc")
            .expect("lane")
            .expect("rows survive");
        assert!(rows[0][0].as_u64().unwrap_or(0) > 0);
    }

    /// Reopening a committed v18 cache reads the persisted `hist.body_text_rg`
    /// row in O(1) without running the full `measure_body_text_rg` scan. An
    /// older v18 cache without the table (or with a stale generation) falls
    /// back to `measure_body_text_rg` and persists the row on the next
    /// `checkpoint()`.
    #[test]
    fn reopen_uses_persisted_body_text_rg_without_running_full_probe() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
        let expected = store.body_text_rg;
        assert!(store.has_persisted_body_text_rg());
        drop(store);

        let before = RG_PROBE_CALLS.with(std::cell::Cell::get);
        let reopened = SqlStore::open_limited(&file, Some(256 << 20)).expect("cached reopen");
        let after = RG_PROBE_CALLS.with(std::cell::Cell::get);
        assert_eq!(
            after, before,
            "reopen of a committed cache must use hist.body_text_rg without scanning hist.body"
        );
        assert_eq!(reopened.body_text_rg, expected);
        assert!(reopened.has_persisted_body_text_rg());

        // Simulate a pre-upgrade v18 file without `hist.body_text_rg`.
        reopened
            .conn
            .execute_batch("DROP TABLE hist.body_text_rg; CHECKPOINT;")
            .expect("drop body_text_rg");
        drop(reopened);

        let before_fallback = RG_PROBE_CALLS.with(std::cell::Cell::get);
        let mut fallback = SqlStore::open_limited(&file, Some(256 << 20)).expect("fallback reopen");
        let after_fallback = RG_PROBE_CALLS.with(std::cell::Cell::get);
        assert_eq!(
            after_fallback,
            before_fallback + 1,
            "missing hist.body_text_rg must fall back to measure_body_text_rg"
        );
        assert_eq!(fallback.body_text_rg, expected);
        assert!(!fallback.has_persisted_body_text_rg());

        // Checkpointing persists the row so the next open skips the probe.
        fallback.checkpoint().expect("checkpoint persists rg");
        assert!(fallback.has_persisted_body_text_rg());
        drop(fallback);

        let before_after_ckpt = RG_PROBE_CALLS.with(std::cell::Cell::get);
        let fast = SqlStore::open_limited(&file, Some(256 << 20)).expect("post-ckpt reopen");
        let after_after_ckpt = RG_PROBE_CALLS.with(std::cell::Cell::get);
        assert_eq!(after_after_ckpt, before_after_ckpt);
        assert_eq!(fast.body_text_rg, expected);

        // A stale gen row falls back to measure_body_text_rg rather than trusting
        // out-of-date geometry.
        fast.conn
            .execute_batch("UPDATE hist.body_text_rg SET gen = gen - 1; CHECKPOINT;")
            .expect("stale gen");
        drop(fast);

        let before_stale = RG_PROBE_CALLS.with(std::cell::Cell::get);
        let stale = SqlStore::open_limited(&file, Some(256 << 20)).expect("stale reopen");
        let after_stale = RG_PROBE_CALLS.with(std::cell::Cell::get);
        assert_eq!(after_stale, before_stale + 1);
        assert_eq!(stale.body_text_rg, expected);
    }

    /// A limited store keeps its limit whenever it reopens its file: when a
    /// retired instance recovers, and when a domain-rule change recreates the
    /// file (merkle-spec §6.4, rv-367 P3-3).
    #[test]
    fn a_limited_store_keeps_its_memory_limit_when_it_reopens_its_file() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(256 << 20)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        store
            .query("SET lock_configuration=true")
            .expect_err("a one-way lock retires the instance");
        assert!(
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").is_none(),
            "the next sync recovers the instance"
        );
        assert_eq!(
            next_caller_sees(&store, "memory_limit"),
            "256.0 MiB",
            "the recovered instance lost the limit"
        );
        sync_ambient(&mut store, &fixture_v1(), "b3c:v1").expect("a rule change recreates");
        assert_eq!(
            next_caller_sees(&store, "memory_limit"),
            "256.0 MiB",
            "the recreated file lost the limit"
        );
    }

    /// The defect itself, at the grain the card measured it: call 1 sets, call
    /// 2 must not see it. `memory_limit` AND `threads`, so this is about the
    /// GLOBAL class and not one name — `SET memory_limit='1MB'` on a
    /// fleet-shared root was the starvation.
    #[test]
    fn a_caller_set_does_not_reach_the_next_caller() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let engine_memory = next_caller_sees(&store, "memory_limit");
        let engine_threads = next_caller_sees(&store, "threads");
        assert_ne!(
            engine_memory, "953.6 MiB",
            "the fixture must not already sit at the value call 1 sets, or \
             this test cannot fail"
        );

        // Call 1: the hostile (or merely careless) caller.
        store
            .query("SET memory_limit='1GB'")
            .expect("lane")
            .expect("the caller's own SET still succeeds — NO-SANDBOX");
        assert_eq!(
            next_caller_sees(&store, "memory_limit"),
            engine_memory,
            "call 1's memory_limit reached call 2 — that is the starvation"
        );

        store
            .query("SET threads=2")
            .expect("lane")
            .expect("the caller's own SET still succeeds");
        assert_eq!(
            next_caller_sees(&store, "threads"),
            engine_threads,
            "the leak is the GLOBAL class, not one setting name"
        );
    }

    /// The trap the card named explicitly: the restore must reapply the
    /// ENGINE's `temp_directory`/`max_temp_directory_size`
    /// ([`apply_spill_containment`], card `sql-spill-config-lockout`), never
    /// `DuckDB`'s defaults — a `RESET`-shaped fix would silently unbound the
    /// spill that ENOSPC'ed a host.
    #[test]
    fn restoring_config_reapplies_the_engines_spill_bound_not_duckdbs_default() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let engine_temp = next_caller_sees(&store, "temp_directory");
        let engine_budget = next_caller_sees(&store, "max_temp_directory_size");
        assert!(
            engine_temp.starts_with(dir.path().to_str().expect("utf8 dir")),
            "precondition: the engine owns temp_directory, drawer-derived: {engine_temp}"
        );

        store
            .query("SET temp_directory='/tmp/mrd-caller-owned-spill'")
            .expect("lane")
            .expect("the caller's own SET succeeds");

        assert_eq!(
            next_caller_sees(&store, "temp_directory"),
            engine_temp,
            "the next caller must spill into the ENGINE's drawer-derived dir, \
             not the previous caller's path and not DuckDB's cwd-relative default"
        );
        assert_eq!(
            next_caller_sees(&store, "max_temp_directory_size"),
            engine_budget,
            "and under the ENGINE's bound, not DuckDB's %-of-disk default"
        );
        assert!(
            !engine_budget.contains('%'),
            "the bound restored is a real size: {engine_budget}"
        );
    }

    /// `DuckDB` derives settings from settings: `memory_limit` re-derives
    /// `write_buffer_row_group_memory_limit`, and `threads` re-derives
    /// `worker_threads`. A single restore pass would leave a derived name at
    /// the caller's value depending on sort order — this pins that the derived
    /// ones come back too.
    #[test]
    fn derived_settings_come_back_with_the_setting_they_derive_from() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let before: Vec<(String, String)> = ["max_memory", "write_buffer_row_group_memory_limit"]
            .iter()
            .map(|n| ((*n).to_owned(), next_caller_sees(&store, n)))
            .collect();

        store
            .query("SET memory_limit='1GB'")
            .expect("lane")
            .expect("the caller's own SET succeeds");

        for (name, was) in &before {
            assert_eq!(
                &next_caller_sees(&store, name),
                was,
                "{name} is derived from memory_limit and must come back with it"
            );
        }
    }

    /// The error path is not a place config can hide.
    ///
    /// **Why this is two halves and not one.** A caller who moved config and
    /// THEN failed is the case worth guarding, but the lane cannot be handed
    /// one: `run_query` prepares exactly ONE statement, so `SET x; <bad>` never
    /// reaches the `SET`. So this pins the two halves that ARE reachable —
    /// (1) through the lane, a failing statement still answers the caller's own
    /// error, which is the return shape the restore must not disturb; (2) at
    /// function grain, `restore_global_config` puts back a `SET` made on a
    /// connection whose statement then errored, which is exactly the state
    /// `SqlStore::query` hands it when `run_query` returns `Err`.
    ///
    /// This test is deliberately NOT the guard for the lane wiring — it stays
    /// green if the restore call is deleted from
    /// [`SqlStore::query`] (measured by mutation). The wiring is guarded by
    /// `a_caller_set_does_not_reach_the_next_caller` and the two beside it,
    /// which go RED under that mutation.
    #[test]
    fn the_error_path_is_not_a_place_config_can_hide() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let engine_threads = next_caller_sees(&store, "threads");

        // (1) Through the lane: the caller's own error survives the restore.
        let refusal = store
            .query("SELECT * FROM no_such_table")
            .expect("lane")
            .expect_err("the caller's own SQL failed");
        assert!(
            refusal.contains("no_such_table"),
            "the caller's error is theirs, verbatim, restore or no restore: {refusal}"
        );

        // (2) At function grain: the state the lane hands the restore on Err.
        let conn = store.connection().try_clone().expect("clone");
        let before = global_config_snapshot(&conn).expect("snapshot");
        conn.execute_batch("SET threads=2;").expect("caller SET");
        run_query(&conn, "SELECT * FROM no_such_table")
            .expect_err("the statement fails after the SET");
        assert!(
            restore_global_config(&conn, &before).is_empty(),
            "the restore puts everything back on the error path too"
        );
        drop(conn);

        assert_eq!(
            next_caller_sees(&store, "threads"),
            engine_threads,
            "a failed statement's config change must not outlive it either"
        );
    }

    /// Even a single configuration lock is an unrestorable setting. The SQL
    /// driver accepts it, but the lane reports the failed restore and sync
    /// recovers the engine policy by opening a fresh instance of the same file.
    #[test]
    fn a_caller_lock_retires_the_instance_and_sync_recovers() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = open_settled(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let error = store
            .query("SET lock_configuration=true")
            .expect_err("a one-way lock cannot be restored");
        assert!(error.to_string().contains("lock_configuration"), "{error}");
        assert!(store.begin_read().is_err(), "retired instance");
        assert!(sync_ambient(&mut store, &fixture_v1(), "b3b:v1").is_none());
        store
            .query("SET threads=2")
            .expect("recovered lane")
            .expect("unlocked");
        assert_eq!(
            next_caller_sees(&store, "write_buffer_row_group_count"),
            "1"
        );
    }

    /// The restore is honest about what it could not put back: it names the
    /// setting instead of reporting a clean pass. Uses a value `DuckDB` will
    /// not accept back (`force_variant_shredding` reports `INVALID`, which is
    /// not a legal input) to drive the unrestorable branch deliberately.
    #[test]
    fn the_restore_names_what_it_could_not_put_back() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let store = SqlStore::open(&tmp_store(&dir)).expect("open");
        let conn = store.connection().try_clone().expect("clone");

        // A snapshot claiming a value DuckDB refuses as input. This is the
        // shape `force_variant_shredding` really has (value `INVALID`), staged
        // here without depending on that one setting keeping that value.
        let before = vec![("memory_limit".to_owned(), "not-a-size".to_owned())];
        let unrestored = restore_global_config(&conn, &before);
        assert_eq!(
            unrestored,
            vec!["memory_limit".to_owned()],
            "a setting that will not go back is NAMED, not silently dropped"
        );

        // And the ordinary path reports nothing.
        let clean = global_config_snapshot(&conn).expect("snapshot");
        assert!(
            restore_global_config(&conn, &clean).is_empty(),
            "an undisturbed instance restores clean"
        );
    }
}

#[cfg(test)]
mod escalation_tests {
    //! An append's escalation (merkle-spec §6.4, the SQL memory policy):
    //! the redo is atomic, and the raise ends on every path.
    use super::config_scope_tests::next_caller_sees;
    use super::tests::{corpus, fixture_v1, sync_ambient, tmp_store};
    use super::*;
    use std::sync::atomic::AtomicBool;

    const STEADY: u64 = 64 << 20;
    const RAISED: u64 = 1 << 30;
    /// The steady limit [`versions`]' heavy page is refused under. `DuckDB`
    /// spills the page's rows to the temporary directory inside [`STEADY`],
    /// so this fixture needs a lower one: measured, 8, 16 and 32 MiB refuse
    /// the append and 64 MiB does not.
    const REFUSING: u64 = 16 << 20;

    /// Sets its flag when dropped: a stand-in for the caller's reservation.
    struct Hold(Arc<AtomicBool>);

    impl Drop for Hold {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn hold() -> (Hold, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        (Hold(Arc::clone(&dropped)), dropped)
    }

    /// The instance's `memory_limit` read on `conn` itself, not through the
    /// read lane a retired instance refuses.
    fn limit_on(conn: &Connection) -> String {
        conn.query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
            r.get::<_, String>(0)
        })
        .expect("limit")
    }

    /// Reads the instance's `memory_limit` when dropped: what the limit was
    /// when the reservation it stands for was released.
    struct Witness(Connection, Arc<Mutex<Option<String>>>);

    impl Drop for Witness {
        fn drop(&mut self) {
            let seen = self
                .0
                .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                    r.get::<_, String>(0)
                })
                .ok();
            *self.1.lock().unwrap() = seen;
        }
    }

    /// Forty linked pages.
    fn pages(version: &str) -> Vec<(String, String)> {
        (0..40)
            .map(|i| {
                (
                    format!("p{i:02}.md"),
                    format!(
                        "# Page {i} {version}\n\nsee [[p{:02}]] and [[p{:02}]]\n- [ ] task {i}\n",
                        (i + 1) % 40,
                        (i + 7) % 40
                    ),
                )
            })
            .collect()
    }

    fn docs_of(files: &[(String, String)]) -> model::Docs {
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, r)| (p.as_str(), r.as_str()))
            .collect();
        corpus(&refs)
    }

    /// v1: the forty pages. v2: ten of them changed, five added, and last in
    /// path order a long-heading page whose rows outgrow [`REFUSING`] (a
    /// 32 KiB heading over 64 KiB of sections, as `sql_op`'s named-limit test).
    fn versions() -> (model::Docs, model::Docs) {
        let v1 = pages("one");
        let mut v2: Vec<(String, String)> = pages("one")
            .into_iter()
            .enumerate()
            .map(|(i, page)| {
                if i % 4 == 0 {
                    pages("two").swap_remove(i)
                } else {
                    page
                }
            })
            .collect();
        for i in 40..45 {
            v2.push((format!("p{i:02}.md"), format!("# New {i}\n\nsee [[p00]]\n")));
        }
        let mut heavy = format!("# {}\n\n", "h".repeat(32 << 10));
        while heavy.len() < 64 << 10 {
            heavy.push_str("##\n");
        }
        v2.push(("zz-heavy.md".to_owned(), heavy));
        (docs_of(&v1), docs_of(&v2))
    }

    /// Every hist table's rows, digested in a stable order; the pin ledger
    /// without its wall-clock `applied_at`.
    fn hist_digest(store: &SqlStore) -> Vec<(String, String)> {
        let conn = store.connection();
        let mut stmt = conn
            .prepare(
                "SELECT table_name FROM duckdb_tables() \
                 WHERE database_name = current_database() AND schema_name = 'hist' \
                 ORDER BY table_name",
            )
            .expect("tables");
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .expect("tables")
            .collect::<Result<_, _>>()
            .expect("tables");
        assert!(tables.len() > 10, "the hist tables: {tables:?}");
        tables
            .into_iter()
            .map(|table| {
                let rows = if table == "pin" {
                    "SELECT * EXCLUDE (applied_at) FROM hist.pin".to_owned()
                } else {
                    format!("SELECT * FROM hist.{table}")
                };
                let digest: String = conn
                    .query_row(
                        &format!(
                            "SELECT count(*)::VARCHAR || ':' || coalesce(md5(string_agg(\
                             md5(r::VARCHAR), '' ORDER BY md5(r::VARCHAR))), 'EMPTY') \
                             FROM ({rows}) r"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|e| panic!("digest {table}: {e}"));
                (table, digest)
            })
            .collect()
    }

    fn sync_docs(
        store: &mut SqlStore,
        docs: &model::Docs,
        fingerprint: &str,
    ) -> Result<Option<AppendCounts>, ViewError> {
        let ambient = model::RootedCorpus::ambient(docs);
        store.sync(docs, &ambient, None, None, fingerprint, None)
    }

    /// Condition 1 of the 16b4 ruling: an append refused for memory after it
    /// has written batches inside its transaction leaves the store as it
    /// was, and the escalated redo yields exactly the store one
    /// unconstrained append yields.
    #[test]
    fn a_refused_append_leaves_the_store_and_its_redo_equals_an_unconstrained_append() {
        let (v1, v2) = versions();
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(REFUSING)).expect("open");
        sync_docs(&mut store, &v1, "b3b:v1").expect("v1 fits the steady limit");
        let before = hist_digest(&store);

        FLUSH_EACH_MEMBER.with(|on| on.set(true));
        FLUSHED_BATCHES.with(|n| n.set(0));
        let refused = sync_docs(&mut store, &v2, "b3b:v2");
        FLUSH_EACH_MEMBER.with(|on| on.set(false));
        let error = refused.expect_err("the heavy page's rows outgrow the steady limit");
        assert!(error.is_memory_limit(), "refused for memory: {error}");
        assert!(
            FLUSHED_BATCHES.with(std::cell::Cell::get) > 0,
            "the refusal came after the append wrote batches in its transaction"
        );
        assert_eq!(
            hist_digest(&store),
            before,
            "a refused append leaves no rows and no pin"
        );

        let (reservation, released) = hold();
        let counts = {
            let mut raised = store
                .raise_memory_limit(RAISED, reservation)
                .expect("raise");
            sync_docs(&mut raised, &v2, "b3b:v2").expect("the escalated redo appends")
        };
        assert!(
            released.load(Ordering::SeqCst),
            "the raise ended with the redo"
        );
        assert_eq!(counts.map(|c| c.generation), Some(2));

        let other = tempfile::tempdir().expect("tmpdir");
        let mut reference = SqlStore::open(&tmp_store(&other)).expect("open");
        sync_docs(&mut reference, &v1, "b3b:v1").expect("v1");
        sync_docs(&mut reference, &v2, "b3b:v2").expect("v2 unconstrained");
        // Digesting the heavy page's rows needs more than the steady limit.
        let redone = hist_digest(&store.raise_memory_limit(RAISED, ()).expect("raise"));
        assert_eq!(
            redone,
            hist_digest(&reference),
            "the escalated redo yields the store one unconstrained append yields"
        );
    }

    /// Condition 2: the raise ends on success and on unwinding, putting the
    /// steady limit back before the hold is released; a read ending during
    /// the raise restores toward the raised limit, not the steady one.
    #[test]
    fn a_raise_ends_on_success_and_on_unwind_and_a_read_meanwhile_keeps_it() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        assert_eq!(next_caller_sees(&store, "memory_limit"), "64.0 MiB");

        let seen = Arc::new(Mutex::new(None));
        let witness = Witness(
            store.connection().try_clone().expect("clone"),
            Arc::clone(&seen),
        );
        let (reservation, released) = hold();
        {
            let raised = store
                .raise_memory_limit(RAISED, (reservation, witness))
                .expect("raise");
            assert_eq!(next_caller_sees(&raised, "memory_limit"), "1.0 GiB");
            raised
                .query("SET memory_limit='2GB'")
                .expect("lane")
                .expect("a caller's SET mid-raise");
            assert_eq!(
                next_caller_sees(&raised, "memory_limit"),
                "1.0 GiB",
                "a read ending mid-raise restores the raised limit, not the steady one"
            );
            assert!(!released.load(Ordering::SeqCst), "held while raised");
        }
        assert!(
            released.load(Ordering::SeqCst),
            "released when the raise ends"
        );
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some("64.0 MiB"),
            "the steady limit is back before the reservation is released"
        );
        assert_eq!(next_caller_sees(&store, "memory_limit"), "64.0 MiB");

        let (reservation, released) = hold();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _raised = store
                .raise_memory_limit(RAISED, reservation)
                .expect("raise");
            panic!("an append that panics mid-raise");
        }));
        assert!(unwound.is_err());
        assert!(released.load(Ordering::SeqCst), "released on unwind");
        assert_eq!(
            next_caller_sees(&store, "memory_limit"),
            "64.0 MiB",
            "the steady limit is back after an unwind"
        );
        assert!(
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").is_none(),
            "the store serves after an unwound raise"
        );
    }

    /// Condition 2's last path: when `DuckDB` cannot lower the limit (here a
    /// caller's one-way `lock_configuration` mid-raise), the instance is
    /// retired and keeps the hold until it closes; the next sync reopens the
    /// file under the steady limit and the hold is released.
    #[test]
    fn a_raise_that_cannot_lower_its_limit_keeps_the_hold_until_the_instance_closes() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (reservation, released) = hold();
        {
            let raised = store
                .raise_memory_limit(RAISED, reservation)
                .expect("raise");
            raised
                .query("SET lock_configuration=true")
                .expect_err("a one-way lock retires the instance");
        }
        assert!(
            !released.load(Ordering::SeqCst),
            "the limit stayed raised, so the hold stays with the instance"
        );
        assert!(
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").is_none(),
            "the next sync recovers the instance"
        );
        assert!(
            released.load(Ordering::SeqCst),
            "the closed instance released its hold"
        );
        assert_eq!(next_caller_sees(&store, "memory_limit"), "64.0 MiB");
    }

    /// The same path when `memory_limit` alone stays up, as when running
    /// reads hold the memory a lower limit needs (no writer setting moved,
    /// so no read's restore retires the instance first): the raise's own end
    /// retires it and parks the hold; the next sync reopens the file under
    /// the steady limit and the hold is released (rv-372 P2-1).
    #[test]
    fn a_raise_whose_limit_alone_stays_up_retires_the_instance_itself() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let (reservation, released) = hold();
        let raised = store
            .raise_memory_limit(RAISED, reservation)
            .expect("raise");
        KEEP_MEMORY_LIMIT.with(|keep| keep.set(true));
        drop(raised);
        KEEP_MEMORY_LIMIT.with(|keep| keep.set(false));
        assert_eq!(
            limit_on(store.connection()),
            "1.0 GiB",
            "the stand-in kept the raised limit"
        );
        assert!(
            store.policy.check().is_err(),
            "the raise's end retired the instance"
        );
        assert!(
            !released.load(Ordering::SeqCst),
            "the hold stays with the instance that kept the raised limit"
        );
        assert!(
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").is_none(),
            "the next sync recovers the instance"
        );
        assert!(
            released.load(Ordering::SeqCst),
            "the closed instance released its hold"
        );
        assert_eq!(next_caller_sees(&store, "memory_limit"), "64.0 MiB");
    }

    /// A raise whose guarded work replaced the instance (a fingerprint-domain
    /// change recreates the file) keeps its hold while a read still holds
    /// the old, raised instance, and releases it when that read ends; with no
    /// such read it releases it at once (rv-372 P2-1).
    #[test]
    fn a_replaced_instance_keeps_the_hold_until_its_last_read_ends() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open_limited(&file, Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");

        let read = store.begin_read().expect("a read on the old instance");
        let (reservation, released) = hold();
        {
            let mut raised = store
                .raise_memory_limit(RAISED, reservation)
                .expect("raise");
            *raised = SqlStore::recreate(&file, Some(STEADY), None).expect("recreate");
        }
        assert!(
            !released.load(Ordering::SeqCst),
            "a read still holds the raised instance, so its hold stays"
        );
        drop(read);
        assert!(
            released.load(Ordering::SeqCst),
            "the hold ends with the old instance's last read"
        );

        let (reservation, released) = hold();
        {
            let mut raised = store
                .raise_memory_limit(RAISED, reservation)
                .expect("raise");
            *raised = SqlStore::recreate(&file, Some(STEADY), None).expect("recreate");
        }
        assert!(
            released.load(Ordering::SeqCst),
            "with no read on the old instance the hold ends with it"
        );
        assert_eq!(next_caller_sees(&store, "memory_limit"), "64.0 MiB");
    }

    /// A read whose restore has taken its target holds a raise off until it
    /// has restored: the raise begun meanwhile waits for the lock, so the
    /// read cannot put the steady limit back under it (rv-372 P2-1, the
    /// lock the probe below exercises, made deterministic).
    #[test]
    fn a_raise_waits_for_a_read_restoring_toward_the_steady_limit() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let shared = Arc::new(Mutex::new(store));
        let (pause, paused) = std::sync::mpsc::channel();
        let read = {
            let store = shared.lock().unwrap();
            *store.policy.pause_in_restore.lock().unwrap() = Some(pause);
            store.begin_held_read(&shared).expect("begin")
        };
        let reader = std::thread::spawn(move || read.run("SELECT 1").expect("run").expect("rows"));
        paused.recv().expect("the read's restore took its target");
        let mut store = shared.lock().unwrap();
        let raised = store.raise_memory_limit(RAISED, ()).expect("raise");
        reader.join().expect("reader");
        assert_eq!(
            limit_on(raised.connection()),
            "1.0 GiB",
            "the read restored before the raise, not under it"
        );
        drop(raised);
        assert_eq!(limit_on(store.connection()), "64.0 MiB");
    }

    /// The raised-configuration lock (rv-372's probe): four readers open
    /// reads under the store lock and run them outside it, as the door
    /// does, across 500 raises and their ends. No read's restore puts the
    /// steady limit back under a running raise, nor the raised one back
    /// after it ended.
    #[test]
    fn reads_ending_across_raises_never_leave_the_wrong_limit() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        const CYCLES: usize = 500;
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open_limited(&tmp_store(&dir), Some(STEADY)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        let shared = Arc::new(Mutex::new(store));
        let stop = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let stop = Arc::clone(&stop);
                let reads = Arc::clone(&reads);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let read = {
                            let store = shared.lock().unwrap();
                            store.begin_held_read(&shared).expect("begin")
                        };
                        read.run("SELECT 1").expect("run").expect("rows");
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        let (mut under, mut after) = (0, 0);
        for _ in 0..CYCLES {
            let mut store = shared.lock().unwrap();
            {
                let raised = store.raise_memory_limit(RAISED, ()).expect("raise");
                for _ in 0..3 {
                    if limit_on(raised.connection()) != "1.0 GiB" {
                        under += 1;
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
            // No read begins while the store lock is held; reads already
            // running end meanwhile.
            std::thread::sleep(Duration::from_millis(2));
            if limit_on(store.connection()) != "64.0 MiB" {
                after += 1;
            }
            drop(store);
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().expect("reader");
        }
        let end = limit_on(shared.lock().unwrap().connection());
        assert!(
            reads.load(Ordering::Relaxed) >= CYCLES / 2,
            "reads raced the raises"
        );
        assert_eq!(
            (under, after, end.as_str()),
            (0, 0, "64.0 MiB"),
            "steady limit under a raise, raised limit after it, the end"
        );
    }

    /// Condition 4: each of `DuckDB`'s three memory refusals reads as one,
    /// "failed to allocate data of size" among them; other errors do not.
    #[test]
    fn every_duckdb_memory_refusal_wording_is_a_memory_limit_error() {
        let conn = Connection::open_in_memory().expect("open");
        let refusal = |text: &str| {
            conn.query_row(&format!("SELECT error('{text}')"), [], |r| {
                r.get::<_, String>(0)
            })
            .expect_err("error() raises")
        };
        for wording in [
            "failed to pin block of size 256.0 KiB (256.1 MiB/256.0 MiB used)",
            "could not allocate block of size 256.0 KiB (255.8 MiB/256.0 MiB used)",
            "failed to allocate data of size 4.0 MiB (26.9 MiB/27.0 MiB used)",
        ] {
            assert!(is_memory_limit_error(&refusal(wording)), "{wording}");
        }
        assert!(!is_memory_limit_error(&refusal("Conflicting lock is held")));
    }

    #[test]
    fn is_clean_for_close_tracks_writes_checkpoint_reopen_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut store = SqlStore::open(&file).unwrap();
        // Fresh schema init wrote DDL without an explicit checkpoint.
        assert!(!store.is_clean_for_close(), "fresh store is dirty");
        store.checkpoint().unwrap();
        assert!(
            store.is_clean_for_close(),
            "explicit checkpoint clears dirty state and WAL"
        );

        let docs = fixture_v1();
        let corpus = model::RootedCorpus::ambient(&docs);
        store
            .sync(&docs, &corpus, None, None, "b3b:g1", None)
            .unwrap();
        assert!(!store.is_clean_for_close(), "append marks store dirty");
        store.checkpoint().unwrap();
        assert!(
            store.is_clean_for_close(),
            "checkpoint after append marks store clean"
        );

        // No-op sync and read queries leave a clean store clean.
        assert!(
            store
                .sync(&docs, &corpus, None, None, "b3b:g1", None)
                .unwrap()
                .is_none()
        );
        let _ = store.query("SELECT count(*) FROM doc").unwrap().unwrap();
        assert!(store.is_clean_for_close(), "reads keep store clean");

        // Reopening an already-checkpointed file with no WAL starts clean.
        drop(store);
        let reopened = SqlStore::open(&file).unwrap();
        assert!(
            reopened.is_clean_for_close(),
            "reopened clean file starts clean"
        );
        drop(reopened);

        // A non-empty WAL on disk marks the store dirty.
        let store = SqlStore::open(&file).unwrap();
        std::fs::write(wal_path(&file), b"nonempty").unwrap();
        assert!(!store.is_clean_for_close(), "non-empty WAL is dirty");
        let _ = std::fs::remove_file(wal_path(&file));
    }

    #[test]
    fn pause_snapshot_reader_blocks_new_reads_without_inflating_wait_count() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let docs = fixture_v1();
        let corpus = model::RootedCorpus::ambient(&docs);
        let mut store = SqlStore::open(&file).unwrap();
        store
            .sync(&docs, &corpus, None, None, "b3b:g1", None)
            .unwrap();
        let reader = store.snapshot_reader().unwrap();
        let shared = Arc::new(Mutex::new(store));

        // Before pause: snapshot reader opens a read cleanly.
        let r1 = reader.begin(&shared, None).unwrap().expect("snapshot read");
        drop(r1);

        {
            let mut guard = shared.lock().unwrap();
            let pause = guard.pause_snapshot_reader();
            assert!(
                reader.begin(&shared, None).unwrap().is_none(),
                "paused snapshot reader admits no new reads"
            );
            assert!(
                guard.wait_for_reads(Duration::from_millis(10)),
                "pause must not inflate active-read policy count"
            );
            guard.checkpoint().unwrap();
            assert!(guard.is_clean_for_close());
            drop(pause);
        }

        // After pause drops: snapshot reader works again.
        let r2 = reader
            .begin(&shared, None)
            .unwrap()
            .expect("restored snapshot read");
        assert!(r2.run("SELECT count(*) FROM doc").unwrap().is_ok());
    }

    #[test]
    fn failed_checkpoint_retires_reopens_under_pause_and_close_without_checkpoint_keeps_wal() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        // Build a corpus large enough that compressing/checkpointing its WAL
        // exceeds a 4 MiB DuckDB memory limit while WAL replay and SELECT fit.
        let mut docs = model::Docs::new();
        for i in 0_u64..200 {
            let mut body = format!("# Doc {i}\n\n");
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs.insert(format!("d{i:03}.md"), Arc::new(model::build(body, parsed)));
        }
        let corpus = model::RootedCorpus::ambient(&docs);
        {
            let mut seed = SqlStore::open_limited(&file, Some(64 << 20)).unwrap();
            seed.sync(&docs, &corpus, None, None, "b3b:g1", None)
                .unwrap();
            seed.prepare_close_without_checkpoint().unwrap();
        }
        assert!(
            wal_nonempty(&file),
            "prepare_close_without_checkpoint must leave the WAL intact on disk"
        );

        let store = SqlStore::open_limited(&file, Some(4 << 20)).unwrap();
        let reader = store.snapshot_reader().unwrap();
        let shared = Arc::new(Mutex::new(store));
        {
            let mut guard = shared.lock().unwrap();
            let _pause = guard.pause_snapshot_reader();
            let err = guard
                .checkpoint()
                .expect_err("CHECKPOINT on multi-MiB WAL must fail under 4 MiB limit");
            assert!(
                err.is_memory_limit(),
                "expected memory-limit failure, got: {err}"
            );
            assert!(
                guard.is_retired(),
                "failed CHECKPOINT must retire the invalidated DuckDB attachment"
            );
            // Reopening must succeed even while SnapshotReaderPause is held
            // (no cloned connection may keep the old DB file open).
            guard
                .recover_retired()
                .expect("recover_retired must reopen cleanly while snapshot reader is paused");
            assert!(!guard.is_retired());
            assert!(
                reader.begin(&shared, None).unwrap().is_none(),
                "snapshot reader must remain paused across recover_retired"
            );
        }
        // After pause drops, both regular and snapshot queries succeed.
        {
            let guard = shared.lock().unwrap();
            let (_, rows) = guard.query("SELECT count(*) FROM doc").unwrap().unwrap();
            assert_eq!(rows[0][0], serde_json::json!(200));
        }
        let snap = reader
            .begin(&shared, None)
            .unwrap()
            .expect("snapshot reader restored after reopen");
        let (_, rows) = snap.run("SELECT count(*) FROM doc").unwrap().unwrap();
        assert_eq!(rows[0][0], serde_json::json!(200));
    }

    #[test]
    fn failed_checkpoint_body_text_rg_commit_retires_invalidated_attachment_for_retry() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut docs = model::Docs::new();
        for i in 0_u64..200 {
            let mut body = format!("# Doc {i}\n\n");
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs.insert(format!("d{i:03}.md"), Arc::new(model::build(body, parsed)));
        }
        let corpus = model::RootedCorpus::ambient(&docs);
        {
            let mut seed = SqlStore::open_limited(&file, Some(64 << 20)).unwrap();
            seed.conn
                .execute_batch("PRAGMA checkpoint_threshold = '1GB'")
                .unwrap();
            seed.sync(&docs, &corpus, None, None, "b3b:g1", None)
                .unwrap();
            seed.conn
                .execute_batch("UPDATE hist.body_text_rg SET gen = 0")
                .unwrap();
            seed.prepare_close_without_checkpoint().unwrap();
        }
        assert!(
            wal_nonempty(&file),
            "seed must leave a multi-MiB WAL on disk"
        );

        let mut store = SqlStore::open_limited(&file, Some(16 << 20)).unwrap();
        assert!(
            store.needs_body_text_rg_persist(),
            "stale hist.body_text_rg must leave store in MeasuredUnpersisted"
        );
        // Force DuckDB's COMMIT autocheckpoint to run on the multi-MiB WAL
        // while persisting hist.body_text_rg under a tight 4 MiB memory limit.
        store
            .conn
            .execute_batch("SET memory_limit = '4MiB'; PRAGMA checkpoint_threshold = '1KB';")
            .unwrap();

        let err = store
            .checkpoint()
            .expect_err("COMMIT autocheckpoint on multi-MiB WAL must OOM under 4 MiB limit");
        assert!(
            err.is_memory_limit(),
            "expected memory-limit failure at COMMIT, got: {err}"
        );
        assert!(
            store.is_retired(),
            "failed COMMIT autocheckpoint in checkpoint() must retire the invalidated attachment"
        );

        store
            .recover_retired()
            .expect("recover_retired must reopen cleanly after failed COMMIT autocheckpoint");
        assert!(!store.is_retired());
        {
            let mut raised = store
                .raise_memory_limit(64 << 20, None::<()>)
                .expect("raise memory_limit for retry");
            raised.checkpoint().expect(
                "escalated retry checkpoint must succeed after reopening invalidated attachment",
            );
            assert!(raised.has_persisted_body_text_rg());
        }
        let (_, rows) = store.query("SELECT count(*) FROM doc").unwrap().unwrap();
        assert_eq!(rows[0][0], serde_json::json!(200));
    }
}

#[cfg(test)]
mod column_miss_tests {
    use super::tests::{fixture_v1, sync_ambient, tmp_store};
    use super::*;

    fn store() -> (tempfile::TempDir, SqlStore) {
        let dir = tempfile::tempdir().expect("tmpdir");
        let mut store = SqlStore::open(&tmp_store(&dir)).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        (dir, store)
    }

    /// The refusal as it was before the column arm: `DuckDB`'s words through
    /// [`teach`] alone.
    fn taught_alone(store: &SqlStore, query: &str) -> String {
        let conn = store.connection();
        let error = match conn.prepare(query) {
            Err(e) => e,
            Ok(mut stmt) => stmt.query([]).map(|_| ()).expect_err("the probe refuses"),
        };
        teach(&error.to_string())
    }

    /// A relation's columns through `information_schema` — a catalog route
    /// independent of the one the refusal reads.
    fn listed(store: &SqlStore, schema: &str, relation: &str) -> String {
        store
            .connection()
            .query_row(
                "SELECT string_agg(column_name, ', ' ORDER BY ordinal_position) \
                 FROM information_schema.columns \
                 WHERE table_catalog = current_database() \
                   AND table_schema = ? AND table_name = ?",
                [schema, relation],
                |r| r.get::<_, String>(0),
            )
            .expect("the relation is in the catalog")
    }

    /// The most-guessed miss: `about` on `record`, where `DuckDB` offers only
    /// `status`. Its words stay first and whole; the real columns follow.
    #[test]
    fn a_column_miss_on_record_lists_its_columns() {
        let (_dir, store) = store();
        let query = "SELECT about FROM record";
        let got = store
            .query(query)
            .expect("lane")
            .expect_err("about is no column");
        let columns = listed(&store, "main", "record");
        assert!(
            columns.contains("path"),
            "the catalog route works: {columns}"
        );
        assert_eq!(
            got,
            format!("{}\nrecord columns: {columns}", taught_alone(&store, query))
        );
    }

    /// `body` guessed as a column of `main.body` (it is `text`).
    #[test]
    fn a_column_miss_on_main_body_lists_its_columns() {
        let (_dir, store) = store();
        // Through an alias: a bare `body` binds the whole row of `body`.
        let query = "SELECT b.body FROM main.body b";
        let got = store
            .query(query)
            .expect("lane")
            .expect_err("body is no column");
        let columns = listed(&store, "main", "body");
        assert!(
            columns.contains("text"),
            "the catalog route works: {columns}"
        );
        assert_eq!(
            got,
            format!("{}\nbody columns: {columns}", taught_alone(&store, query))
        );
    }

    /// A miss in a join of two face relations lists both, each once, though
    /// the statement names each more than once; the relation the error names
    /// comes first.
    #[test]
    fn a_column_miss_in_a_join_lists_both_relations_once() {
        let (_dir, store) = store();
        let query = "SELECT doc.bytes, record.about FROM doc JOIN record ON record.path = doc.path";
        let got = store
            .query(query)
            .expect("lane")
            .expect_err("about is no column");
        assert!(
            got.contains("\"record\" does not have a column"),
            "a qualified miss: {got}"
        );
        assert_eq!(
            got,
            format!(
                "{}\nrecord columns: {}\ndoc columns: {}",
                taught_alone(&store, query),
                listed(&store, "main", "record"),
                listed(&store, "main", "doc"),
            )
        );
    }

    /// Every other refusal is untouched, byte for byte: a syntax error, a
    /// view-DML refusal, and a column miss on a relation outside the face.
    #[test]
    fn other_refusals_are_unchanged() {
        let (_dir, store) = store();
        for query in [
            "SELEC about FROM record",
            "DELETE FROM record",
            "WITH t AS (SELECT 1 AS a) SELECT b FROM t",
        ] {
            let got = store
                .query(query)
                .expect("lane")
                .expect_err("the probe refuses");
            assert_eq!(got, taught_alone(&store, query), "{query}");
        }
    }

    /// `sql.snapshot.age`: `hist.pin_meta.sampled_utc_ms` is stored as a UTC
    /// epoch `BIGINT` independent of `hist.pin.applied_at` (naive `TIMESTAMP`),
    /// so shifting `applied_at` by +8 h (as a loaded `icu` timezone flip does)
    /// and reopening the store leaves `SqlRead::sampled_utc_ms()` untouched.
    #[test]
    fn pin_meta_sampled_utc_ms_survives_reopen_and_applied_at_skew() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = tmp_store(&dir);
        let expected_utc_ms: i64 = 1_766_680_000_123;
        {
            let mut store = SqlStore::open(&path).expect("open");
            let docs = fixture_v1();
            let catalog = model::catalog::EagerCatalog::new(&docs);
            let corpus = model::RootedCorpus::ambient(&docs);
            store
                .sync_catalog_at(
                    &catalog,
                    &corpus,
                    None,
                    None,
                    "b3b:v1",
                    None,
                    Some(expected_utc_ms),
                )
                .expect("sync");
            // Simulate a +8h timezone flip on naive `hist.pin.applied_at` and
            // load `icu` if installed in this environment.
            store
                .conn
                .execute_batch("UPDATE hist.pin SET applied_at = applied_at + INTERVAL 8 HOUR;")
                .expect("skew applied_at");
            let _ = store
                .conn
                .execute_batch("LOAD icu; SET TimeZone = 'Asia/Shanghai';");
            store.checkpoint().expect("checkpoint");
        }
        let store = SqlStore::open(&path).expect("reopen");
        let read = store.begin_read().expect("begin_read");
        assert_eq!(read.sampled_utc_ms(), Some(expected_utc_ms));
    }

    /// PR #674 R1 P1 #2: a transient open-time probe error (OOM or IO) opens
    /// conservatively at 1 thread gated (`max_rg_bytes == u64::MAX`), and must
    /// NEVER persist that sentinel into `hist.body_text_rg` on checkpoint or
    /// sync — so the next healthy reopen restores normal multi-threaded mode.
    #[test]
    fn transient_probe_error_fallback_is_never_persisted_on_checkpoint_or_sync() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = tmp_store(&dir);
        {
            let mut store = SqlStore::open_limited(&path, Some(256 << 20)).expect("open");
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
            store.checkpoint().expect("checkpoint");
        }
        // Drop `hist.body_text_rg` to simulate a pre-upgrade v18 file, then
        // inject an OOM refusal on the next open's probe.
        {
            let raw = open_sql_cache(&path).expect("raw open");
            raw.execute_batch("DROP TABLE hist.body_text_rg;")
                .expect("drop body_text_rg");
        }
        INJECT_PROBE_ERROR.with(|slot| slot.set(Some("Out of Memory Error: could not allocate")));
        let mut store = SqlStore::open_limited(&path, Some(256 << 20)).expect("open under oom");
        assert_eq!(store.body_text_rg.max_rg_bytes, u64::MAX);
        assert!(
            !store.needs_body_text_rg_persist(),
            "transient fallback must not claim measured-unpersisted state"
        );
        store.checkpoint().expect("checkpoint under fallback");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v2").expect("sync under fallback");
        store.checkpoint().expect("checkpoint after sync");
        drop(store);

        // Next healthy open must NOT see a persisted `u64::MAX` sentinel and
        // must measure the real (small) row-group bytes.
        let reopened = SqlStore::open_limited(&path, Some(256 << 20)).expect("reopen healthy");
        assert_ne!(
            reopened.body_text_rg.max_rg_bytes,
            u64::MAX,
            "transient fallback sentinel must never be persisted to hist.body_text_rg"
        );
    }

    /// PR #674 R1 P1 #4: even when `hist.body_text_rg` is intact for the
    /// current pin generation, opening a cache whose `hist.body` or
    /// `hist.body_text` table is missing must recreate the cache instead of
    /// trusting the cached row-group row.
    #[test]
    fn cached_body_text_rg_still_repairs_missing_body_tables_on_open() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = tmp_store(&dir);
        {
            let mut store = SqlStore::open_limited(&path, Some(256 << 20)).expect("open");
            sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("sync");
            store.checkpoint().expect("checkpoint");
        }
        {
            let raw = open_sql_cache(&path).expect("raw open");
            // Leave `hist.pin` and `hist.body_text_rg` intact, drop `hist.body`.
            raw.execute_batch("DROP VIEW main.body; DROP TABLE hist.body;")
                .expect("drop body");
        }
        let repaired = SqlStore::open_limited(&path, Some(256 << 20))
            .expect("missing hist.body with intact body_text_rg must recreate cleanly");
        assert!(
            repaired.pin().expect("pin").is_none(),
            "recreated store must start empty"
        );
    }

    /// PR #690 R2 (`append-batched-commit P1`): when `append_batched`'s `COMMIT`
    /// fails (e.g. `DuckDB` autocheckpoint OOM invalidating the attached catalog),
    /// it must roll back and retire the invalidated attachment so `recover_retired`
    /// reopens cleanly for an escalated retry.
    #[test]
    fn append_batched_commit_oom_retires_invalidated_attachment_for_recovery() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut docs = model::Docs::new();
        for i in 0_u64..200 {
            let mut body = format!("# Doc {i}\n\n");
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs.insert(format!("d{i:03}.md"), Arc::new(model::build(body, parsed)));
        }
        let corpus = model::RootedCorpus::ambient(&docs);
        {
            let mut seed = SqlStore::open_limited(&file, Some(64 << 20)).unwrap();
            seed.conn
                .execute_batch("PRAGMA checkpoint_threshold = '1GB'")
                .unwrap();
            seed.sync(&docs, &corpus, None, None, "b3b:g1", None)
                .unwrap();
            seed.prepare_close_without_checkpoint().unwrap();
        }
        assert!(wal_nonempty(&file), "seed must leave multi-MiB WAL on disk");

        let mut store = SqlStore::open_limited(&file, Some(16 << 20)).unwrap();
        assert_eq!(
            store.committed_gen(),
            1,
            "finalize_open must seed committed_gen from open schema pin"
        );
        let epoch_before = store.commit_epoch();
        store
            .conn
            .execute_batch("SET memory_limit = '4MiB'; PRAGMA checkpoint_threshold = '1KB';")
            .unwrap();
        let mut docs2 = docs.clone();
        let edited = "# Doc 0\n\nedited\n".to_owned();
        let parsed = syntax::parse(&edited);
        docs2.insert("d000.md".to_owned(), Arc::new(model::build(edited, parsed)));
        let corpus2 = model::RootedCorpus::ambient(&docs2);

        let err = store
            .sync(&docs2, &corpus2, None, None, "b3b:g2", None)
            .expect_err("append_batched COMMIT autocheckpoint must OOM under 4 MiB limit");
        assert!(
            err.is_memory_limit(),
            "expected memory-limit failure at append_batched COMMIT, got: {err}"
        );
        assert!(
            store.is_retired(),
            "failed append_batched COMMIT must retire the invalidated DuckDB attachment"
        );
        assert!(
            store.commit_epoch() > epoch_before,
            "PR #719 R2 P1: COMMIT OOM must advance commit_epoch before returning Err"
        );
        assert_eq!(
            store.committed_gen(),
            2,
            "PR #719 R2 P1: COMMIT OOM must advance committed_gen to plan generation"
        );

        store
            .recover_retired()
            .expect("recover_retired must reopen cleanly after failed append_batched COMMIT");
        assert!(!store.is_retired());
        assert!(
            store.commit_epoch() > epoch_before,
            "replace_instance must preserve commit_epoch across reopen"
        );
        {
            let mut raised = store
                .raise_memory_limit(64 << 20, None::<()>)
                .expect("raise memory_limit for retry");
            raised
                .sync(&docs2, &corpus2, None, None, "b3b:g2", None)
                .expect("escalated retry sync must succeed after reopening invalidated attachment");
        }
        let (_, rows) = store.query("SELECT count(*) FROM doc").unwrap().unwrap();
        assert_eq!(rows[0][0], serde_json::json!(200));
    }

    /// PR #690 R1/R2 (`checkpoint-swallowed P1`): when `try_cluster_frontmatter_best_effort`
    /// fails `CHECKPOINT` (invalidating the `DuckDB` catalog), it must retire the
    /// invalidated attachment (reopening immediately when idle, or staying retired
    /// when an active read pins the old instance) instead of leaking a poisoned handle.
    #[test]
    fn try_cluster_frontmatter_checkpoint_oom_retires_and_recovers_invalidated_attachment() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut docs = model::Docs::new();
        for i in 0_u64..220 {
            let mut body = format!(
                "---\nk0: a\nk1: b\nk2: c\nk3: d\nk4: e\nk5: f\nk6: g\nk7: h\nk8: i\nk9: j\n---\n# Doc {i}\n\n"
            );
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs.insert(format!("d{i:04}.md"), Arc::new(model::build(body, parsed)));
        }
        let corpus = model::RootedCorpus::ambient(&docs);
        {
            let mut seed = SqlStore::open_limited(&file, Some(64 << 20)).unwrap();
            seed.conn
                .execute_batch("PRAGMA checkpoint_threshold = '1GB'")
                .unwrap();
            let mut tiny = model::Docs::new();
            let one = "# Seed\n\nhello\n".to_owned();
            let parsed = syntax::parse(&one);
            tiny.insert("seed.md".to_owned(), Arc::new(model::build(one, parsed)));
            let tiny_corpus = model::RootedCorpus::ambient(&tiny);
            seed.sync(&tiny, &tiny_corpus, None, None, "b3b:g1", None)
                .unwrap();
            seed.sync(&docs, &corpus, None, None, "b3b:g2", None)
                .unwrap();
            seed.prepare_close_without_checkpoint().unwrap();
        }
        assert!(wal_nonempty(&file), "seed must leave multi-MiB WAL on disk");

        // Case 1: idle store — failed pre-sort CHECKPOINT retires the
        // invalidated attachment (never recovering in place silently), and an
        // explicit `recover_retired()` reopens cleanly so subsequent queries
        // see all 220 committed docs.
        {
            let mut store = SqlStore::open_limited(&file, Some(16 << 20)).unwrap();
            store
                .conn
                .execute_batch("SET memory_limit = '4MiB'")
                .unwrap();
            let err = store
                .try_cluster_frontmatter_best_effort()
                .expect_err("failed pre-sort CHECKPOINT must return underlying DuckDB error");
            assert!(
                err.is_memory_limit(),
                "propagated error must preserve is_memory_limit for SqlEscalation::run_capped: {err}"
            );
            assert!(
                store.is_retired(),
                "failed pre-sort CHECKPOINT must retire the invalidated attachment"
            );
            store
                .recover_retired()
                .expect("explicit recover_retired reopens intact WAL cleanly");
            assert!(!store.is_retired());
            let (_, rows) = store
                .query("SELECT count(*) FROM doc")
                .expect("reopened store must serve queries")
                .expect("query returned rows");
            assert_eq!(rows[0][0], serde_json::json!(220));
        }

        // Case 2: active read holds the policy — clustering skips immediately
        // without running CHECKPOINT, retiring the store, or killing the read.
        {
            let store = SqlStore::open_limited(&file, Some(16 << 20)).unwrap();
            let shared = Arc::new(Mutex::new(store));
            let held_read = {
                let mut guard = shared.lock().unwrap();
                let read = guard.begin_held_read(&shared).unwrap();
                guard
                    .conn
                    .execute_batch("SET memory_limit = '4MiB'")
                    .unwrap();
                guard
                    .try_cluster_frontmatter_best_effort()
                    .expect("active read skips clustering without error");
                assert!(
                    !guard.is_retired(),
                    "clustering must skip cleanly while an active read holds the store"
                );
                read
            };
            let (_, rows) = held_read
                .run("SELECT count(*) FROM doc")
                .expect("active read survives skipped clustering")
                .expect("query returned rows");
            assert_eq!(rows[0][0], serde_json::json!(220));
        }
    }

    /// PR #700 R1 P0: when `try_cluster_frontmatter_best_effort` fails `CHECKPOINT`
    /// and the WAL cannot be replayed on reopen (torn WAL / IO error), `SqlStore`
    /// must NEVER silently `recreate()` an empty gen-0 database and leave the
    /// store unretired serving 0 rows.
    #[test]
    fn pr700_r1_p0_failed_cluster_checkpoint_never_recreates_empty_and_serves_zero_rows() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut docs = model::Docs::new();
        for i in 0_u64..220 {
            let mut body = format!(
                "---\nk0: a\nk1: b\nk2: c\nk3: d\nk4: e\nk5: f\nk6: g\nk7: h\nk8: i\nk9: j\n---\n# Doc {i}\n\n"
            );
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs.insert(format!("d{i:04}.md"), Arc::new(model::build(body, parsed)));
        }
        let corpus = model::RootedCorpus::ambient(&docs);
        {
            let mut seed = SqlStore::open_limited(&file, Some(64 << 20)).unwrap();
            seed.conn
                .execute_batch("PRAGMA checkpoint_threshold = '1GB'")
                .unwrap();
            let mut tiny = model::Docs::new();
            let one = "# Seed\n\nhello\n".to_owned();
            let parsed = syntax::parse(&one);
            tiny.insert("seed.md".to_owned(), Arc::new(model::build(one, parsed)));
            let tiny_corpus = model::RootedCorpus::ambient(&tiny);
            seed.sync(&tiny, &tiny_corpus, None, None, "b3b:g1", None)
                .unwrap();
            seed.sync(&docs, &corpus, None, None, "b3b:g2", None)
                .unwrap();
            seed.prepare_close_without_checkpoint().unwrap();
        }
        assert!(wal_nonempty(&file), "seed must leave multi-MiB WAL on disk");

        let mut store = SqlStore::open_limited(&file, Some(16 << 20)).unwrap();
        store
            .conn
            .execute_batch("SET memory_limit = '4MiB'")
            .unwrap();
        // Corrupt the on-disk WAL right before pre-sort CHECKPOINT OOMs,
        // simulating a torn WAL / IO failure on reopen.
        let mut wal = file.as_os_str().to_os_string();
        wal.push(".wal");
        std::fs::write(&wal, b"corrupt-torn-wal-payload").unwrap();

        let _ = store.try_cluster_frontmatter_best_effort();

        // Either the store is retired (so callers get an error and rebuild on
        // the next sync), OR it still holds the committed 220 docs — NEVER an
        // unretired empty gen-0 store answering 0 rows!
        if !store.is_retired() {
            let (_, rows) = store
                .query("SELECT count(*) FROM doc")
                .expect("unretired store must be queryable")
                .expect("query returned rows");
            assert_eq!(
                rows[0][0],
                serde_json::json!(220),
                "unretired store must NEVER silently recreate empty and answer 0 rows"
            );
        }
    }

    #[test]
    fn prepare_close_without_checkpoint_returns_err_when_configuration_locked() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let file = tmp_store(&dir);
        let mut store = SqlStore::open(&file).expect("open");
        sync_ambient(&mut store, &fixture_v1(), "b3b:v1").expect("cold");
        assert!(wal_nonempty(&file), "synced store must have non-empty WAL");

        let lock_err = store
            .query("SET lock_configuration=true")
            .expect_err("SET lock_configuration=true must retire the store");
        assert!(
            lock_err.to_string().contains("lock_configuration"),
            "unexpected lock error: {lock_err}"
        );
        assert!(store.is_retired(), "store must be retired");

        let pragma_err = store
            .prepare_close_without_checkpoint()
            .expect_err("PRAGMA disable_checkpoint_on_shutdown must surface its error when locked");
        let msg = pragma_err.to_string();
        assert!(
            msg.contains("checkpoint_on_shutdown") || msg.contains("locked"),
            "unexpected PRAGMA error: {msg}"
        );
    }
}

#[cfg(test)]
mod catalog_tests;

#[cfg(test)]
mod incremental_tests;
