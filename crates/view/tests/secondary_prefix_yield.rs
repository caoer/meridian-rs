//! Duplicate-copy resolution when an active folder and an older copy in a
//! secondary place stand in the corpus at the same time (card U27).
//!
//! Covers both halves:
//! 1. Without `secondary:` in `meridian/domain.md`: `[[<id>]]` is ambiguous
//!    (`link.candidates` / `frontmatter_link.candidates` list both copies), a
//!    sibling inside the older folder resolves `[[<id>]]` and pins on `<id>` to
//!    the older copy, and a shorter secondary prefix wins even from external
//!    pages.
//! 2. With `secondary:` declared in `meridian/domain.md`: candidates under any
//!    declared prefix yield to any candidate outside them across `[[<id>]]`,
//!    pins (`walk` / `lock_pin_colors` / `sql lock`), `backlink`, and
//!    incremental `SqlStore` updates — while untouched records only under the
//!    secondary prefix, explicit full paths into it, and `record` rows for both
//!    on-disk files keep working.

use std::sync::Arc;

use model::selector::Color;
use model::{Docs, Document, RootedCorpus};
use view::store::SqlStore;
use view::walk::{Direction, lock_pin_colors, walk};

fn doc(path: &str, raw: &str) -> Arc<Document> {
    let mut d = model::build(raw.to_owned(), syntax::parse(raw));
    if let model::NodeKind::Document { path: p, .. } = &mut d.root.kind {
        path.clone_into(p);
    }
    Arc::new(d)
}

fn anchor_fp(d: &Document, anchor_id: &str) -> String {
    let target = model::resolve(d, &model::Ref::anchor(anchor_id.to_owned()).unwrap())
        .expect("anchor resolves");
    model::fingerprint::fingerprint_span(d, &target.span, model::fingerprint::removals_slice(d))
        .expect("non-empty span")
        .into_string()
}

fn lock_block(object: &str, anchor_id: &str, fp: &str) -> String {
    let mut l = lock::Lock::new();
    l.upsert_pin(lock::PinEntry::new(
        object,
        "0123456789abcdef0123456789abcdef01234567",
        lock::Selector::Path(vec![format!("^{anchor_id}")]),
        fp,
    ));
    format!("{}\n", lock::render(&l))
}

/// Build a corpus with:
/// - `live/a1b2c3d4/a1b2c3d4.md`: active copy (updated content + `status: In Progress`)
/// - `past/a1/a1b2c3d4/a1b2c3d4.md`: older copy (stale content + `status: Done`)
/// - `past/b2/b2c3d4e5/b2c3d4e5.md`: untouched record only in the second place
/// - `tasks/t1.md`: external referrer with frontmatter `owner: "[[a1b2c3d4]]"`,
///   body `[[a1b2c3d4]]`, `[[b2c3d4e5]]`, explicit `[[past/a1/a1b2c3d4/a1b2c3d4]]`,
///   and a pin on bare `a1b2c3d4` matching the active copy's `^n1`
/// - `past/a1/a1b2c3d4/note.md`: sibling inside the older folder linking to
///   `[[a1b2c3d4]]` and pinning bare `a1b2c3d4` at the active copy's `^n1`
fn duplicate_corpus(domain_md: Option<&str>) -> Docs {
    let active_raw = "---\ntype: agent\nstatus: In Progress\nsession: s1\naliases: [live-alias]\n---\n\
                      # Card\n\nActive state after waking. ^n1\n";
    let older_raw = "---\ntype: agent\nstatus: Done\nsession: s0\naliases: [live-alias]\n---\n\
                     # Card\n\nStale state before waking. ^n1\n";
    let past_only_raw = "---\ntype: agent\nstatus: Done\nsession: s0\n---\n\
                         # Past Only\n\nUntouched record. ^p1\n";

    let active_doc = doc("live/a1b2c3d4/a1b2c3d4.md", active_raw);
    let active_fp = anchor_fp(&active_doc, "n1");

    let task_raw = format!(
        "---\ntype: task\nstatus: In Progress\nowner: \"[[a1b2c3d4]]\"\n---\n\
         # Task\n\nSee [[a1b2c3d4]], [[b2c3d4e5]], [[live-alias]], and [[past/a1/a1b2c3d4/a1b2c3d4]].\n\n\
         {}",
        lock_block("a1b2c3d4", "n1", &active_fp)
    );
    let sibling_raw = format!(
        "---\ntype: memo\n---\n\
         # Sibling Note\n\nBack to [[a1b2c3d4]] and [[a1b2c3d4/a1b2c3d4]].\n\n\
         {}",
        lock_block("a1b2c3d4", "n1", &active_fp)
    );

    let mut docs = Docs::new();
    docs.insert("live/a1b2c3d4/a1b2c3d4.md".to_owned(), active_doc);
    docs.insert(
        "past/a1/a1b2c3d4/a1b2c3d4.md".to_owned(),
        doc("past/a1/a1b2c3d4/a1b2c3d4.md", older_raw),
    );
    docs.insert(
        "past/b2/b2c3d4e5/b2c3d4e5.md".to_owned(),
        doc("past/b2/b2c3d4e5/b2c3d4e5.md", past_only_raw),
    );
    docs.insert("tasks/t1.md".to_owned(), doc("tasks/t1.md", &task_raw));
    docs.insert(
        "past/a1/a1b2c3d4/note.md".to_owned(),
        doc("past/a1/a1b2c3d4/note.md", &sibling_raw),
    );
    if let Some(md) = domain_md {
        docs.insert(
            model::DOMAIN_CONFIG_PATH.to_owned(),
            doc(model::DOMAIN_CONFIG_PATH, md),
        );
    }
    docs
}

fn query_pairs(conn: &duckdb::Connection, sql: &str) -> Vec<(String, String)> {
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn query_opt_str(conn: &duckdb::Connection, sql: &str) -> Option<String> {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn store_opt_str(store: &SqlStore, sql: &str) -> Option<String> {
    let (_, rows) = store.query(sql).unwrap().unwrap();
    rows[0][0].as_str().map(str::to_owned)
}

#[test]
fn without_secondary_prefix_duplicate_name_is_ambiguous_and_sibling_hits_older_copy() {
    let docs = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    let conn = view::build_memory(&docs, "b3:base").unwrap();

    // 1. [[a1b2c3d4]] from external tasks/t1.md picks live/ only by path length,
    //    and records BOTH candidates (ambiguous) in `link` and `frontmatter_link`.
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("[live/a1b2c3d4/a1b2c3d4.md, past/a1/a1b2c3d4/a1b2c3d4.md]")
    );
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT candidates::VARCHAR FROM frontmatter_link WHERE src_path='tasks/t1.md' AND key='owner'"
        )
        .as_deref(),
        Some("[live/a1b2c3d4/a1b2c3d4.md, past/a1/a1b2c3d4/a1b2c3d4.md]")
    );

    // 2. From inside the older folder, [[a1b2c3d4]] resolves to the OLDER copy
    //    because same-directory wins in `pick_source_relative`.
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );

    // 3. The pin on bare `a1b2c3d4` from inside the older folder resolves to the
    //    older copy and colors RED (content-drifted against the live copy's fp).
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );
    let colors = lock_pin_colors(&docs);
    let sibling_pin = colors
        .iter()
        .find(|p| p.src_path == "past/a1/a1b2c3d4/note.md")
        .unwrap();
    assert!(
        matches!(sibling_pin.color, Color::Red(_)),
        "without secondary:, sibling pin hits stale copy and drifts: {:?}",
        sibling_pin.color
    );

    // 4. Backlinks split: the sibling links to the older copy.
    let older_backlinks = query_pairs(
        &conn,
        "SELECT src_path, kind FROM backlink WHERE path='past/a1/a1b2c3d4/a1b2c3d4.md' ORDER BY src_path, kind",
    );
    assert!(
        older_backlinks
            .iter()
            .any(|(src, _)| src == "past/a1/a1b2c3d4/note.md")
    );

    // 5. `record` lists both copies while both files exist in the hash domain.
    let records = query_pairs(
        &conn,
        "SELECT path, status FROM record WHERE type='agent' ORDER BY path",
    );
    assert_eq!(
        records,
        vec![
            ("live/a1b2c3d4/a1b2c3d4.md".into(), "In Progress".into()),
            ("past/a1/a1b2c3d4/a1b2c3d4.md".into(), "Done".into()),
            ("past/b2/b2c3d4e5/b2c3d4e5.md".into(), "Done".into()),
        ]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn secondary_prefix_yields_for_links_pins_backlinks_and_keeps_past_only_reachable() {
    let docs = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    ));
    let conn = view::build_memory(&docs, "b3:sec").unwrap();

    // 1. [[a1b2c3d4]], [[a1b2c3d4/a1b2c3d4]], and shared alias [[live-alias]]
    //    all resolve unambiguously (candidates IS NULL) to the live copy —
    //    even from a sibling inside `past/a1/a1b2c3d4/`.
    for (src, target) in [
        ("tasks/t1.md", "a1b2c3d4"),
        ("tasks/t1.md", "live-alias"),
        ("past/a1/a1b2c3d4/note.md", "a1b2c3d4"),
        ("past/a1/a1b2c3d4/note.md", "a1b2c3d4/a1b2c3d4"),
    ] {
        assert_eq!(
            query_opt_str(
                &conn,
                &format!(
                    "SELECT dest_path FROM link WHERE src_path='{src}' AND target_raw='{target}'"
                )
            )
            .as_deref(),
            Some("live/a1b2c3d4/a1b2c3d4.md"),
            "link {target} from {src} should resolve to live copy"
        );
        assert_eq!(
            query_opt_str(
                &conn,
                &format!(
                    "SELECT candidates::VARCHAR FROM link WHERE src_path='{src}' AND target_raw='{target}'"
                )
            ),
            None,
            "link {target} from {src} should be unambiguous (candidates NULL)"
        );
    }
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM frontmatter_link WHERE src_path='tasks/t1.md' AND key='owner'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT candidates::VARCHAR FROM frontmatter_link WHERE src_path='tasks/t1.md' AND key='owner'"
        ),
        None
    );

    // 2. Untouched record ONLY in `past/` still resolves cleanly, and an
    //    explicit full path into `past/` still reaches the older copy.
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM link WHERE src_path='tasks/t1.md' AND target_raw='b2c3d4e5'"
        )
        .as_deref(),
        Some("past/b2/b2c3d4e5/b2c3d4e5.md")
    );
    assert_eq!(
        query_opt_str(
            &conn,
            "SELECT dest_path FROM link WHERE src_path='tasks/t1.md' AND target_raw='past/a1/a1b2c3d4/a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );

    // 3. Pins on bare `a1b2c3d4` from BOTH `tasks/t1.md` and `past/a1/a1b2c3d4/note.md`
    //    resolve to the live copy in SQL `lock`, `lock_pin_colors`, and `walk`.
    assert_eq!(
        query_pairs(
            &conn,
            "SELECT src_path, dest_path FROM lock ORDER BY src_path"
        ),
        vec![
            (
                "past/a1/a1b2c3d4/note.md".into(),
                "live/a1b2c3d4/a1b2c3d4.md".into()
            ),
            ("tasks/t1.md".into(), "live/a1b2c3d4/a1b2c3d4.md".into()),
        ]
    );
    let colors = lock_pin_colors(&docs);
    assert_eq!(colors.len(), 2);
    for pin in &colors {
        assert_eq!(
            pin.color,
            Color::Green,
            "pin from {} should resolve to live copy and color green",
            pin.src_path
        );
    }
    let up =
        walk(&docs, "past/a1/a1b2c3d4/note.md", Direction::Up, None).expect("walk up succeeds");
    assert_eq!(up.entries.len(), 1);
    assert_eq!(up.entries[0].color, Color::Green);
    assert!(
        up.revs_read
            .iter()
            .any(|c| c.path == "live/a1b2c3d4/a1b2c3d4.md"),
        "walk cites live copy: {:?}",
        up.revs_read
    );

    // 4. Backlinks: every [[a1b2c3d4]] edge (body + frontmatter, external +
    //    sibling) points to `live/a1b2c3d4/a1b2c3d4.md`. Only the explicit
    //    full-path link points to `past/a1/a1b2c3d4/a1b2c3d4.md`.
    let live_backlinks = query_pairs(
        &conn,
        "SELECT src_path, kind FROM backlink WHERE path='live/a1b2c3d4/a1b2c3d4.md' ORDER BY src_path, kind",
    );
    assert_eq!(
        live_backlinks,
        vec![
            ("past/a1/a1b2c3d4/note.md".into(), "wikilink".into()),
            ("past/a1/a1b2c3d4/note.md".into(), "wikilink".into()),
            ("tasks/t1.md".into(), "frontmatter".into()),
            ("tasks/t1.md".into(), "wikilink".into()),
            ("tasks/t1.md".into(), "wikilink".into()),
        ]
    );
    let older_backlinks = query_pairs(
        &conn,
        "SELECT src_path, kind FROM backlink WHERE path='past/a1/a1b2c3d4/a1b2c3d4.md' ORDER BY src_path, kind",
    );
    assert_eq!(
        older_backlinks,
        vec![("tasks/t1.md".into(), "wikilink".into())]
    );

    // 5. `record` view still reports every in-domain file on disk (both copies
    //    while both stand, plus the past-only record).
    let records = query_pairs(
        &conn,
        "SELECT path, status FROM record WHERE type='agent' ORDER BY path",
    );
    assert_eq!(
        records,
        vec![
            ("live/a1b2c3d4/a1b2c3d4.md".into(), "In Progress".into()),
            ("past/a1/a1b2c3d4/a1b2c3d4.md".into(), "Done".into()),
            ("past/b2/b2c3d4e5/b2c3d4e5.md".into(), "Done".into()),
        ]
    );
}

#[test]
fn shorter_secondary_prefix_still_yields_to_longer_primary_path() {
    let mut docs = Docs::new();
    docs.insert(
        "active/nested/item1/item1.md".to_owned(),
        doc("active/nested/item1/item1.md", "# Live\n"),
    );
    docs.insert("old/item1.md".to_owned(), doc("old/item1.md", "# Older\n"));
    docs.insert(
        "notes/ref.md".to_owned(),
        doc("notes/ref.md", "See [[item1]].\n"),
    );

    // Without `secondary:`, shorter `old/item1.md` wins by path length.
    let conn_before = view::build_memory(&docs, "b3:before").unwrap();
    assert_eq!(
        query_opt_str(
            &conn_before,
            "SELECT dest_path FROM link WHERE src_path='notes/ref.md'"
        )
        .as_deref(),
        Some("old/item1.md")
    );

    // With `secondary: ["old/"]`, `old/` yields to the longer path outside it.
    docs.insert(
        model::DOMAIN_CONFIG_PATH.to_owned(),
        doc(
            model::DOMAIN_CONFIG_PATH,
            "---\nversion: 2\nsecondary: [\"old/\"]\n---\n# Domain\n",
        ),
    );
    let conn_after = view::build_memory(&docs, "b3:after").unwrap();
    assert_eq!(
        query_opt_str(
            &conn_after,
            "SELECT dest_path FROM link WHERE src_path='notes/ref.md'"
        )
        .as_deref(),
        Some("active/nested/item1/item1.md")
    );
    assert_eq!(
        query_opt_str(
            &conn_after,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='notes/ref.md'"
        ),
        None
    );
}

#[test]
fn sql_store_incremental_sync_reprojects_when_secondary_prefix_toggles() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    // Gen 1: no `secondary:` declared.
    let docs_v1 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v1,
            &RootedCorpus::ambient(&docs_v1),
            None,
            None,
            "b3:v1",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );

    // Gen 2: only `meridian/domain.md` changes to declare `secondary: ["past/"]`.
    let docs_v2 = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    ));
    store
        .sync(
            &docs_v2,
            &RootedCorpus::ambient(&docs_v2),
            None,
            None,
            "b3:v2",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        ),
        None
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );

    // Gen 3: `secondary:` removed again — reverts cleanly on incremental sync.
    let docs_v3 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v3,
            &RootedCorpus::ambient(&docs_v3),
            None,
            None,
            "b3:v3",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );
    assert!(
        store_opt_str(
            &store,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        )
        .is_some()
    );
}

#[test]
fn sql_store_incremental_sync_reprojects_secondary_with_inline_comments() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    // Gen 1: block list with inline comments (including a comma inside a comment).
    let docs_v1 = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary:\n  - \"past/\"  # older, legacy copy\n  - \"archive/\"\n---\n# Domain\n",
    ));
    store
        .sync(
            &docs_v1,
            &RootedCorpus::ambient(&docs_v1),
            None,
            None,
            "b3:v1",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );

    // Gen 2: remove `secondary:` — incremental sync must revert unchanged pages.
    let docs_v2 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v2,
            &RootedCorpus::ambient(&docs_v2),
            None,
            None,
            "b3:v2",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );
    assert!(
        store_opt_str(
            &store,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        )
        .is_some()
    );

    // Gen 3: multiline flow list with inline comments.
    let docs_v3 = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary: [\n  \"past/\", # older copy\n  \"archive/\"\n]\n---\n# Domain\n",
    ));
    store
        .sync(
            &docs_v3,
            &RootedCorpus::ambient(&docs_v3),
            None,
            None,
            "b3:v3",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT candidates::VARCHAR FROM link WHERE src_path='tasks/t1.md' AND target_raw='a1b2c3d4'"
        ),
        None
    );

    // Gen 4: remove `secondary:` again — must revert cleanly from multiline flow too.
    let docs_v4 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v4,
            &RootedCorpus::ambient(&docs_v4),
            None,
            None,
            "b3:v4",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );
}

#[derive(Debug)]
struct FixedSecondaryDomain(Vec<String>);

impl model::HashDomain for FixedSecondaryDomain {
    fn contains(&self, _rel: &str) -> bool {
        true
    }

    fn secondary_prefixes(&self) -> &[String] {
        &self.0
    }
}

#[test]
fn sql_store_sync_honors_hash_domain_secondary_prefixes_without_domain_md() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    // `meridian/domain.md` is absent from `docs` (self-ignored or mdfs_config.yaml),
    // while `corpus.hash_domain()` carries `secondary: ["past/"]`.
    let docs = duplicate_corpus(None);
    let domain = FixedSecondaryDomain(vec!["past/".to_owned()]);
    let corpus = RootedCorpus::ambient(&docs).with_hash_domain(&domain);
    store
        .sync(&docs, &corpus, None, None, "b3:dom_sec", None)
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
}

/// Wrapper over `Docs` with an explicit `CorpusIndex` — lets tests model both
/// a pre-U27 engine (index lacking `secondary_prefixes` even when
/// `meridian/domain.md` declares them) and a self-ignored `meridian/domain.md`
/// or `mdfs_config.yaml` (domain config outside `Docs`, prefixes on the index).
#[derive(Debug)]
struct IndexOverrideCatalog {
    docs: Docs,
    index: model::CorpusIndex,
}

impl IndexOverrideCatalog {
    fn new(docs: Docs, secondary: &[&str]) -> Self {
        let mut index = model::CorpusIndex::new();
        for (path, doc) in &docs {
            index.insert(path, doc);
        }
        let owned: Vec<String> = secondary.iter().map(|s| (*s).to_owned()).collect();
        index.set_secondary_prefixes(&owned);
        Self { docs, index }
    }
}

impl model::catalog::DocumentCatalog for IndexOverrideCatalog {
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &model::NodeRev)> + '_> {
        Box::new(
            self.docs
                .iter()
                .map(|(path, doc)| (path.as_str(), &doc.root.node_rev)),
        )
    }

    fn revision(&self, path: &str) -> Option<&model::NodeRev> {
        self.docs.get(path).map(|doc| &doc.root.node_rev)
    }

    fn index(&self) -> &model::CorpusIndex {
        &self.index
    }

    fn link_roots(&self) -> std::collections::BTreeSet<addr::MountName> {
        std::collections::BTreeSet::new()
    }

    fn pin(
        &self,
        path: &str,
    ) -> std::io::Result<Option<Box<dyn model::catalog::DocumentLease + '_>>> {
        Ok(self
            .docs
            .get(path)
            .map(|doc| model::catalog::resident_lease(doc)))
    }
}

#[test]
fn sql_store_reprojects_legacy_v18_cache_missing_secondary_prefixes_table() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");

    // Simulate a pre-U27 v18 cache on a root whose `meridian/domain.md`
    // ALREADY declared `secondary: ["past/"]`: links were projected without
    // secondary yielding and `hist.secondary_prefixes` did not exist.
    let domain_with_sec = "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n";
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        let pre_u27 = IndexOverrideCatalog::new(duplicate_corpus(Some(domain_with_sec)), &[]);
        store
            .sync_catalog(
                &pre_u27,
                &model::catalog::RootedCatalog::ambient(&pre_u27),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
            )
            .as_deref(),
            Some("past/a1/a1b2c3d4/a1b2c3d4.md")
        );
    }
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE hist.secondary_prefixes")
            .unwrap();
    }

    // Reopen under U27 with the SAME fingerprint (`meridian/domain.md` did not
    // move). The store must detect committed `[]` != live `["past/"]`,
    // incrementally reproject affected links/pins, and record the new
    // prefixes in append-only `hist.secondary_prefixes`.
    let mut store = SqlStore::open(&db_path).unwrap();
    let u27_docs = duplicate_corpus(Some(domain_with_sec));
    let counts = store
        .sync(
            &u27_docs,
            &RootedCorpus::ambient(&u27_docs),
            None,
            None,
            "b3:same_fp",
            None,
        )
        .unwrap();
    assert!(
        counts.is_some(),
        "pre-U27 v18 cache missing hist.secondary_prefixes must reproject when live secondary: is non-empty"
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT prefixes FROM hist.secondary_prefixes ORDER BY gen DESC LIMIT 1"
        )
        .as_deref(),
        Some("[\"past/\"]")
    );
    // Subsequent sync at the same fingerprint is a no-op.
    assert!(
        store
            .sync(
                &u27_docs,
                &RootedCorpus::ambient(&u27_docs),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn sql_store_legacy_v18_cache_without_secondary_is_noop_and_skips_secondary_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");

    let docs_v1 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        store
            .sync(
                &docs_v1,
                &RootedCorpus::ambient(&docs_v1),
                None,
                None,
                "b3:v1",
                None,
            )
            .unwrap();
    }
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE hist.secondary_prefixes")
            .unwrap();
    }

    let mut store = SqlStore::open(&db_path).unwrap();
    // Same fingerprint, no `secondary:` declared => pure no-op.
    assert!(
        store
            .sync(
                &docs_v1,
                &RootedCorpus::ambient(&docs_v1),
                None,
                None,
                "b3:v1",
                None,
            )
            .unwrap()
            .is_none()
    );

    // Steady incremental edit to an unrelated doc (still no `secondary:`) must
    // neither create nor write `hist.secondary_prefixes`.
    let mut docs_v2 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    docs_v2.insert(
        "tasks/t1.md".to_owned(),
        doc("tasks/t1.md", "# Task\n\nUpdated body.\n"),
    );
    assert!(
        store
            .sync(
                &docs_v2,
                &RootedCorpus::ambient(&docs_v2),
                None,
                None,
                "b3:v2",
                None,
            )
            .unwrap()
            .is_some()
    );
    let (_, rows) = store
        .query(
            "SELECT count(*) FROM duckdb_tables() \
             WHERE schema_name = 'hist' AND table_name = 'secondary_prefixes'",
        )
        .unwrap()
        .unwrap();
    assert_eq!(rows[0][0], serde_json::json!(0));
}

#[test]
fn sql_store_secondary_prefixes_table_is_append_only_across_toggles() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    let docs_v1 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v1,
            &RootedCorpus::ambient(&docs_v1),
            None,
            None,
            "b3:v1",
            None,
        )
        .unwrap();
    let docs_v2 = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    ));
    store
        .sync(
            &docs_v2,
            &RootedCorpus::ambient(&docs_v2),
            None,
            None,
            "b3:v2",
            None,
        )
        .unwrap();
    let docs_v3 = duplicate_corpus(Some("---\nversion: 2\n---\n# Domain\n"));
    store
        .sync(
            &docs_v3,
            &RootedCorpus::ambient(&docs_v3),
            None,
            None,
            "b3:v3",
            None,
        )
        .unwrap();

    let (_, rows) = store
        .query("SELECT gen, prefixes FROM hist.secondary_prefixes ORDER BY gen")
        .unwrap()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            vec![serde_json::json!(1), serde_json::json!("[]")],
            vec![serde_json::json!(2), serde_json::json!("[\"past/\"]")],
            vec![serde_json::json!(3), serde_json::json!("[]")],
        ]
    );
}

#[test]
fn sql_store_reprojects_secondary_when_domain_md_is_absent_from_corpus() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    // No `meridian/domain.md` in `Docs` (self-ignored or `mdfs_config.yaml`).
    let cat_v1 = IndexOverrideCatalog::new(duplicate_corpus(None), &[]);
    store
        .sync_catalog(
            &cat_v1,
            &model::catalog::RootedCatalog::ambient(&cat_v1),
            None,
            None,
            "b3:same_fp",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );

    // Toggle `secondary:` on at the SAME fingerprint.
    let cat_v2 = IndexOverrideCatalog::new(duplicate_corpus(None), &["past/"]);
    store
        .sync_catalog(
            &cat_v2,
            &model::catalog::RootedCatalog::ambient(&cat_v2),
            None,
            None,
            "b3:same_fp",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM lock WHERE src_path='past/a1/a1b2c3d4/note.md'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );

    // Toggle `secondary:` off again at the SAME fingerprint.
    let cat_v3 = IndexOverrideCatalog::new(duplicate_corpus(None), &[]);
    store
        .sync_catalog(
            &cat_v3,
            &model::catalog::RootedCatalog::ambient(&cat_v3),
            None,
            None,
            "b3:same_fp",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md")
    );
}

#[test]
fn sql_store_secondary_toggle_skips_unique_non_colliding_secondary_referrers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    // Build a corpus with 1 colliding name (`a1b2c3d4` in both `live/` and `past/`)
    // plus 40 unique files only under `past/`, each referenced by its own page.
    let make_docs = |domain_md: &str| {
        let mut docs = duplicate_corpus(Some(domain_md));
        for i in 0..40 {
            let target = format!("past/u/{i:02}/uniq_{i:02}.md");
            let referrer = format!("refs/ref_{i:02}.md");
            docs.insert(target.clone(), doc(&target, "# Unique Past\n"));
            docs.insert(
                referrer.clone(),
                doc(&referrer, &format!("# Ref {i}\n\nSee [[uniq_{i:02}]].\n")),
            );
        }
        docs
    };

    let docs_v1 = make_docs("---\nversion: 2\n---\n# Domain\n");
    store
        .sync(
            &docs_v1,
            &RootedCorpus::ambient(&docs_v1),
            None,
            None,
            "b3:perf_v1",
            None,
        )
        .unwrap();

    // Toggle `secondary: ["past/"]` on: only `meridian/domain.md` plus the 2
    // docs referencing the colliding `a1b2c3d4` should reproject (3 total),
    // NEVER the 40 docs referencing unique `past/u/...` files.
    let docs_v2 = make_docs("---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n");
    let counts = store
        .sync(
            &docs_v2,
            &RootedCorpus::ambient(&docs_v2),
            None,
            None,
            "b3:perf_v2",
            None,
        )
        .unwrap()
        .expect("secondary toggle must append");
    assert!(
        counts.changed <= 4,
        "toggling secondary: must reproject only domain.md + colliding referrers, not all 40 unique secondary referrers (got changed={})",
        counts.changed
    );
}

#[test]
fn sql_store_self_heals_legacy_single_column_secondary_prefixes_table() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");

    let domain_with_sec = "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n";
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        let pre = IndexOverrideCatalog::new(duplicate_corpus(Some(domain_with_sec)), &[]);
        store
            .sync_catalog(
                &pre,
                &model::catalog::RootedCatalog::ambient(&pre),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
    }
    // Replace `hist.secondary_prefixes` with the short-lived 1-column schema.
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (prefixes TEXT NOT NULL); \
             INSERT INTO hist.secondary_prefixes (prefixes) VALUES ('[]');",
        )
        .unwrap();
    }

    let mut store = SqlStore::open(&db_path).unwrap();
    let docs = duplicate_corpus(Some(domain_with_sec));
    store
        .sync(
            &docs,
            &RootedCorpus::ambient(&docs),
            None,
            None,
            "b3:same_fp",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("live/a1b2c3d4/a1b2c3d4.md")
    );
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT prefixes FROM hist.secondary_prefixes ORDER BY gen DESC LIMIT 1"
        )
        .as_deref(),
        Some("[\"past/\"]")
    );
}

#[test]
fn sql_store_reprojects_cross_root_links_when_mounted_root_toggles_secondary_at_same_fp() {
    #[derive(Debug)]
    struct FpCatalog {
        inner: IndexOverrideCatalog,
        fp: String,
    }
    impl model::catalog::DocumentCatalog for FpCatalog {
        fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &model::NodeRev)> + '_> {
            self.inner.revisions()
        }
        fn revision(&self, path: &str) -> Option<&model::NodeRev> {
            self.inner.revision(path)
        }
        fn index(&self) -> &model::CorpusIndex {
            self.inner.index()
        }
        fn link_roots(&self) -> std::collections::BTreeSet<addr::MountName> {
            self.inner.link_roots()
        }
        fn pin(
            &self,
            path: &str,
        ) -> std::io::Result<Option<Box<dyn model::catalog::DocumentLease + '_>>> {
            self.inner.pin(path)
        }
        fn fingerprint(&self) -> Option<&str> {
            Some(&self.fp)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();

    let mut ambient_docs = Docs::new();
    ambient_docs.insert(
        "note.md".to_owned(),
        doc("note.md", "# Note\n\nSee [[remote:item1]].\n"),
    );
    let ambient = model::catalog::EagerCatalog::new(&ambient_docs);

    let mut remote_docs = Docs::new();
    remote_docs.insert(
        "active/nested/item1.md".to_owned(),
        doc("active/nested/item1.md", "# Active\n"),
    );
    remote_docs.insert("old/item1.md".to_owned(), doc("old/item1.md", "# Old\n"));

    let mount_name = addr::MountName::parse("remote").unwrap();
    let mounts = addr::MountSet::new([mount_name.clone()]);

    // Gen 1: remote root has no `secondary:`, so shorter `old/item1.md` wins.
    let remote_v1 = FpCatalog {
        inner: IndexOverrideCatalog::new(remote_docs.clone(), &[]),
        fp: "b3:remote_same".to_owned(),
    };
    let corpus_v1 =
        model::catalog::RootedCatalog::ambient(&ambient).with_root(mount_name.clone(), &remote_v1);
    store
        .sync_catalog(
            &ambient,
            &corpus_v1,
            Some(&mounts),
            None,
            "b3:amb_same",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_root_path FROM link WHERE src_path='note.md'"
        )
        .as_deref(),
        Some("old/item1.md")
    );

    // Gen 2: remote root toggles `secondary: ["old/"]` at the SAME fingerprint.
    let remote_v2 = FpCatalog {
        inner: IndexOverrideCatalog::new(remote_docs, &["old/"]),
        fp: "b3:remote_same".to_owned(),
    };
    let corpus_v2 =
        model::catalog::RootedCatalog::ambient(&ambient).with_root(mount_name, &remote_v2);
    store
        .sync_catalog(
            &ambient,
            &corpus_v2,
            Some(&mounts),
            None,
            "b3:amb_same",
            None,
        )
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_root_path FROM link WHERE src_path='note.md'"
        )
        .as_deref(),
        Some("active/nested/item1.md")
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn sql_store_reprojects_legacy_one_column_secondary_prefixes_table_when_cleared_or_switched() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");

    // Step 1: build a cache with `secondary: ["past/"]` so links resolve to `live/`.
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        let docs = duplicate_corpus(None);
        let cat = IndexOverrideCatalog::new(docs, &["past/"]);
        store
            .sync_catalog(
                &cat,
                &model::catalog::RootedCatalog::ambient(&cat),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
            )
            .as_deref(),
            Some("live/a1b2c3d4/a1b2c3d4.md")
        );
    }

    // Downgrade `hist.secondary_prefixes` to the legacy 1-column `(prefixes TEXT NOT NULL)`
    // schema holding `["past/"]`.
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (prefixes TEXT NOT NULL); \
             INSERT INTO hist.secondary_prefixes VALUES ('[\"past/\"]');",
        )
        .unwrap();
    }

    // Step 2: reopen and clear `secondary:` to `[]` at the SAME fingerprint.
    // `committed_secondary_prefixes()` must read `["past/"]` from the legacy
    // 1-col table, detect `["past/"] != []`, reproject back to the older copy,
    // and upgrade `hist.secondary_prefixes` to 2-column `(gen, prefixes)`.
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        assert_eq!(
            store.committed_secondary_prefixes().unwrap(),
            vec!["past/".to_owned()],
            "legacy 1-col hist.secondary_prefixes must not be discarded as empty"
        );
        let docs = duplicate_corpus(None);
        let cleared = IndexOverrideCatalog::new(docs, &[]);
        let counts = store
            .sync_catalog(
                &cleared,
                &model::catalog::RootedCatalog::ambient(&cleared),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
        assert!(
            counts.is_some(),
            "clearing secondary: on legacy 1-col table must reproject"
        );
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
            )
            .as_deref(),
            Some("past/a1/a1b2c3d4/a1b2c3d4.md")
        );
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT prefixes FROM hist.secondary_prefixes ORDER BY gen DESC LIMIT 1"
            )
            .as_deref(),
            Some("[]")
        );
    }

    // Step 3: switch `["past/"] -> ["other/"]` on a legacy 1-col table too.
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        let docs = duplicate_corpus(None);
        let cat = IndexOverrideCatalog::new(docs, &["past/"]);
        store
            .sync_catalog(
                &cat,
                &model::catalog::RootedCatalog::ambient(&cat),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
    }
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE hist.secondary_prefixes; \
             CREATE TABLE hist.secondary_prefixes (prefixes TEXT NOT NULL); \
             INSERT INTO hist.secondary_prefixes VALUES ('[\"past/\"]');",
        )
        .unwrap();
    }
    {
        let mut store = SqlStore::open(&db_path).unwrap();
        let docs = duplicate_corpus(None);
        let switched = IndexOverrideCatalog::new(docs, &["other/"]);
        let counts = store
            .sync_catalog(
                &switched,
                &model::catalog::RootedCatalog::ambient(&switched),
                None,
                None,
                "b3:same_fp",
                None,
            )
            .unwrap();
        assert!(
            counts.is_some(),
            "switching secondary: on legacy 1-col table must reproject"
        );
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
            )
            .as_deref(),
            Some("past/a1/a1b2c3d4/a1b2c3d4.md")
        );
        assert_eq!(
            store_opt_str(
                &store,
                "SELECT prefixes FROM hist.secondary_prefixes ORDER BY gen DESC LIMIT 1"
            )
            .as_deref(),
            Some("[\"other/\"]")
        );
    }
}

#[test]
fn eager_catalog_and_sql_store_sync_honor_explicit_empty_secondary_override() {
    use model::catalog::DocumentCatalog as _;

    // `docs` carries a `meridian/domain.md` declaring `secondary: ["past/"]`,
    // but an explicit empty override (`with_secondary_prefixes(&[])` or a
    // `HashDomain` returning `&[]`) must take precedence instead of falling
    // back to `domain.md`.
    let docs = duplicate_corpus(Some(
        "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
    ));
    let catalog = model::catalog::EagerCatalog::new(&docs).with_secondary_prefixes(&[]);
    assert!(
        catalog.secondary_prefixes().is_empty(),
        "explicit empty override must not fall back to domain.md"
    );
    assert!(
        catalog.index().secondary_prefixes().is_empty(),
        "explicit empty override must govern EagerCatalog::index()"
    );

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql.duckdb");
    let mut store = SqlStore::open(&db_path).unwrap();
    let empty_domain = FixedSecondaryDomain(Vec::new());
    let corpus = RootedCorpus::ambient(&docs).with_hash_domain(&empty_domain);
    store
        .sync(&docs, &corpus, None, None, "b3:empty_override", None)
        .unwrap();
    assert_eq!(
        store_opt_str(
            &store,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md' AND target_raw='a1b2c3d4'"
        )
        .as_deref(),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md"),
        "SqlStore::sync with empty HashDomain must override domain.md secondary:"
    );
}
