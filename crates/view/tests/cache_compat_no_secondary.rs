//! Compatibility gate for U27 (`secondary:`) removal — Invariant (a):
//! a SQL cache written by `55160e946` (pre-U27 v18, no `hist.secondary_prefixes`
//! table) or `bf22f2bba` (v18 with `hist.secondary_prefixes`) must open warm
//! with NO cold rebuild, ignoring `hist.secondary_prefixes`, with
//! `model::RESOLVE_REV == 1`, and serve `SnapshotReader::begin` cleanly.

use std::sync::{Arc, Mutex};

use duckdb::Connection;
use view::store::SqlStore;

fn sample_docs() -> model::Docs {
    let mut docs = model::Docs::new();
    for (path, raw) in [
        ("live/a1b2c3d4/a1b2c3d4.md", "# Live\n\nLive card.\n"),
        ("past/a1/a1b2c3d4/a1b2c3d4.md", "# Past\n\nPast card.\n"),
        ("past/a1/a1b2c3d4/note.md", "# Note\n\nSee [[a1b2c3d4]].\n"),
    ] {
        let src = raw.to_owned();
        let parsed = syntax::parse(&src);
        docs.insert(path.to_owned(), Arc::new(model::build(src, parsed)));
    }
    docs
}

#[test]
#[allow(clippy::too_many_lines)]
fn cache_from_55160e946_and_bf22f2bba_opens_warm_ignoring_secondary_prefixes_table() {
    assert_eq!(
        model::RESOLVE_REV,
        1,
        "model::RESOLVE_REV must stay 1 so -s17-r1 drawers stay warm"
    );
    let docs = sample_docs();
    let corpus = model::RootedCorpus::ambient(&docs);

    // Case 1: 55160e946-style v18 cache (no `hist.secondary_prefixes` table).
    {
        let dir = tempfile::tempdir().expect("tmpdir");
        let db = dir.path().join("sql.duckdb");
        {
            let mut store = SqlStore::open(&db).expect("seed open");
            let counts = store
                .sync(&docs, &corpus, None, None, "b3b:v1", None)
                .expect("seed sync")
                .expect("cold gen 1");
            assert_eq!(counts.generation, 1);
        }
        {
            let conn = Connection::open(&db).expect("raw open");
            conn.execute_batch("DROP TABLE IF EXISTS hist.secondary_prefixes")
                .expect("drop hist.secondary_prefixes");
        }

        let mut reopened = SqlStore::open(&db).expect("open 55160e946 cache");
        let pin = reopened
            .pin()
            .expect("pin")
            .expect("55160e946 cache must stay warm (no cold rebuild)");
        assert_eq!(pin.generation, 1);
        assert_eq!(pin.fingerprint, "b3b:v1");
        assert!(
            reopened
                .sync(&docs, &corpus, None, None, "b3b:v1", None)
                .expect("same-fp sync")
                .is_none(),
            "same-fp sync on 55160e946 cache must be a no-op"
        );

        let shared = Arc::new(Mutex::new(reopened));
        let snapshots = shared
            .lock()
            .unwrap()
            .snapshot_reader()
            .expect("snapshot_reader");
        let snap = snapshots
            .begin(&shared, None)
            .expect("SnapshotReader::begin must succeed on 55160e946 cache")
            .expect("pinned snapshot");
        let (_, rows) = snap
            .run("SELECT count(*) FROM doc")
            .expect("snapshot run")
            .expect("query must succeed without aborted txn");
        assert_eq!(rows[0][0].as_i64(), Some(3));
        // snapshot: false (`begin_held_read`) on the same warm cache.
        let held = shared
            .lock()
            .unwrap()
            .begin_held_read(&shared)
            .expect("begin_held_read must succeed on 55160e946 cache");
        let (_, held_rows) = held
            .run("SELECT count(*) FROM doc")
            .expect("held run")
            .expect("snapshot:false query must succeed");
        assert_eq!(held_rows[0][0].as_i64(), Some(3));
    }

    // Case 2: bf22f2bba-style v18 cache WITH populated `hist.secondary_prefixes`
    // (2-col with non-empty prefixes, 1-col legacy, and corrupt payload) must
    // open warm with NO cold rebuild and NO reprojection — the extra table is
    // completely ignored.
    for (label, ddl) in [
        (
            "bf22f2bba_two_col",
            "DROP TABLE IF EXISTS hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (gen BIGINT NOT NULL, prefixes TEXT NOT NULL); \
             INSERT INTO hist.secondary_prefixes VALUES (1, '[\"past/\"]');",
        ),
        (
            "legacy_one_col",
            "DROP TABLE IF EXISTS hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (prefixes TEXT NOT NULL); \
             INSERT INTO hist.secondary_prefixes VALUES ('[\"past/\"]');",
        ),
        (
            "corrupt_payload",
            "DROP TABLE IF EXISTS hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (gen BIGINT, prefixes TEXT); \
             INSERT INTO hist.secondary_prefixes VALUES (1, '{not json');",
        ),
    ] {
        let dir = tempfile::tempdir().expect("tmpdir");
        let db = dir.path().join("sql.duckdb");
        {
            let mut store = SqlStore::open(&db).expect("seed open");
            store
                .sync(&docs, &corpus, None, None, "b3b:v1", None)
                .expect("seed sync")
                .expect("cold gen 1");
        }
        {
            let conn = Connection::open(&db).expect("raw open");
            conn.execute_batch(ddl).expect(label);
        }

        let mut reopened = SqlStore::open(&db)
            .unwrap_or_else(|e| panic!("{label}: open must ignore hist.secondary_prefixes: {e}"));
        let pin = reopened
            .pin()
            .expect("pin")
            .unwrap_or_else(|| panic!("{label}: cache must stay warm (no cold rebuild)"));
        assert_eq!(pin.generation, 1, "{label}: generation must stay 1");
        assert!(
            reopened
                .sync(&docs, &corpus, None, None, "b3b:v1", None)
                .expect("same-fp sync")
                .is_none(),
            "{label}: same-fp sync must ignore hist.secondary_prefixes and be a pure no-op"
        );

        let shared = Arc::new(Mutex::new(reopened));
        let snapshots = shared
            .lock()
            .unwrap()
            .snapshot_reader()
            .expect("snapshot_reader");
        let snap = snapshots
            .begin(&shared, None)
            .unwrap_or_else(|e| panic!("{label}: SnapshotReader::begin failed: {e}"))
            .expect("pinned snapshot");
        let (_, rows) = snap
            .run("SELECT count(*) FROM doc")
            .expect("snapshot run")
            .expect("query must succeed");
        assert_eq!(rows[0][0].as_i64(), Some(3), "{label}");
        // snapshot: false (`begin_held_read`) on the same warm cache.
        let held = shared
            .lock()
            .unwrap()
            .begin_held_read(&shared)
            .unwrap_or_else(|e| panic!("{label}: begin_held_read failed: {e}"));
        let (_, held_rows) = held
            .run("SELECT count(*) FROM doc")
            .expect("held run")
            .expect("snapshot:false query must succeed");
        assert_eq!(held_rows[0][0].as_i64(), Some(3), "{label}");
    }
}
