use super::manifest::{discovery_scans, reset_discovery_scans};
use super::{SqlStore, tests};
use crate::{BaseMember, BaseWalk};
use model::catalog::{DocumentCatalog, DocumentLease, EagerCatalog, RootedCatalog};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// Catalog adapter that supplies a generation fingerprint + bounded delta chain
/// (mirroring `WorkspaceEngine`) while counting every `revisions()`,
/// `revision()`, `index()`, and `pin()` call so tests can prove O(changed)
/// behavior structurally.
#[derive(Debug)]
struct DeltaCatalog<'a> {
    eager: EagerCatalog<'a>,
    fingerprint: String,
    deltas: BTreeMap<String, Vec<String>>,
    revisions_calls: Cell<usize>,
    revision_calls: Cell<usize>,
    pin_calls: Cell<usize>,
    index_calls: Cell<usize>,
}

impl<'a> DeltaCatalog<'a> {
    fn new(docs: &'a model::Docs, fingerprint: &str) -> Self {
        Self {
            eager: EagerCatalog::new(docs),
            fingerprint: fingerprint.to_owned(),
            deltas: BTreeMap::new(),
            revisions_calls: Cell::new(0),
            revision_calls: Cell::new(0),
            pin_calls: Cell::new(0),
            index_calls: Cell::new(0),
        }
    }

    fn with_delta(mut self, since: &str, paths: &[&str]) -> Self {
        self.deltas.insert(
            since.to_owned(),
            paths.iter().map(|p| (*p).to_owned()).collect(),
        );
        self
    }

    fn reset_counts(&self) {
        self.revisions_calls.set(0);
        self.revision_calls.set(0);
        self.pin_calls.set(0);
        self.index_calls.set(0);
    }
}

impl DocumentCatalog for DeltaCatalog<'_> {
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &model::NodeRev)> + '_> {
        self.revisions_calls.set(self.revisions_calls.get() + 1);
        self.eager.revisions()
    }

    fn revision(&self, path: &str) -> Option<&model::NodeRev> {
        self.revision_calls.set(self.revision_calls.get() + 1);
        self.eager.revision(path)
    }

    fn index(&self) -> &model::CorpusIndex {
        self.index_calls.set(self.index_calls.get() + 1);
        self.eager.index()
    }

    fn secondary_prefixes(&self) -> std::borrow::Cow<'_, [String]> {
        self.eager.secondary_prefixes()
    }

    fn link_roots(&self) -> BTreeSet<addr::MountName> {
        self.eager.link_roots()
    }

    fn pin(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        self.pin_calls.set(self.pin_calls.get() + 1);
        self.eager.pin(path)
    }

    fn fingerprint(&self) -> Option<&str> {
        Some(&self.fingerprint)
    }

    fn changed_paths_since(&self, since_fingerprint: &str) -> Option<Vec<&str>> {
        if since_fingerprint == self.fingerprint {
            return Some(Vec::new());
        }
        self.deltas
            .get(since_fingerprint)
            .map(|paths| paths.iter().map(String::as_str).collect())
    }
}

fn assert_rooted_surface_matches_fresh(
    store: &SqlStore,
    docs: &model::Docs,
    mounted_name: &addr::MountName,
    mounted_docs: &model::Docs,
    mounts: &addr::MountSet,
    base: Option<&BaseWalk<'_>>,
    exclusion: Option<crate::ExclusionProbe<'_>>,
) {
    let rooted = model::RootedCorpus::ambient(docs).with_root(mounted_name.clone(), mounted_docs);
    let fresh = crate::build_memory_rooted(docs, &rooted, mounts, "b3b:fresh", exclusion, base)
        .expect("fresh rooted build");
    assert_eq!(
        tests::surface_digests(store.connection()),
        tests::surface_digests(&fresh),
        "incremental cache diverged from fresh rooted build"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn incremental_sync_matches_fresh_across_edits_aliases_renames_deletes_rooted_and_bases() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let mut store = SqlStore::open(&file).expect("open");

    let remote_name = addr::MountName::parse("b").expect("mount name");
    let mounts = addr::MountSet::new([remote_name.clone()]);

    let remote_v1 = tests::corpus(&[("remote.md", "# Remote\n\nremote body\n")]);
    let remote_cat_v1 = DeltaCatalog::new(&remote_v1, "b3b:remote-v1");

    let base_v1_members = vec![BaseMember {
        path: "views/board.base".to_owned(),
        bytes: Ok(b"views:\n  - type: table\n    name: Board\n".to_vec()),
    }];
    let base_v1 = BaseWalk {
        members: &base_v1_members,
        fold: "bf:v1",
    };
    let exclusion_v1 = |target: &str| {
        if target == "board.base" || target == "views/board.base" {
            Some(("views/board.base".to_owned(), "non-md".to_owned()))
        } else {
            None
        }
    };

    let v1 = tests::corpus(&[
        (
            "a.md",
            "---\ntype: task\nstatus: Open\naliases: [alpha]\nrelated: \"[[target]]\"\n---\n# A\n\nSee [[beta]] and [[b:remote]] and ![[board.base]].\n\n```meridian-lock\n- object: target\n  selector: [document]\n  fingerprint: \"0000000000000000\"\n  hash: \"1111111111111111\"\n```\n",
        ),
        (
            "target.md",
            "---\ntype: note\naliases: [beta]\n---\n# Target\n\nShared paragraph.\n",
        ),
        (
            "keep.md",
            "---\ntype: note\n---\n# Keep\n\nShared paragraph.\n\nLinks to [[alpha]] and [[target]].\n",
        ),
    ]);

    // Gen 1: cold build.
    let cat_v1 = DeltaCatalog::new(&v1, "b3b:v1");
    let roots_v1 = RootedCatalog::ambient(&cat_v1).with_root(remote_name.clone(), &remote_cat_v1);
    reset_discovery_scans();
    let c1 = store
        .sync_catalog(
            &cat_v1,
            &roots_v1,
            Some(&mounts),
            Some(&exclusion_v1),
            "b3b:v1",
            Some(&base_v1),
        )
        .expect("gen 1")
        .expect("appended");
    assert_eq!(c1.generation, 1);
    assert_eq!(
        discovery_scans().total(),
        0,
        "cold build populates manifest directly without discovery scans"
    );
    assert_rooted_surface_matches_fresh(
        &store,
        &v1,
        &remote_name,
        &remote_v1,
        &mounts,
        Some(&base_v1),
        Some(&exclusion_v1),
    );

    // No-op sync: zero SQL discovery scans, zero revisions(), zero index().
    cat_v1.reset_counts();
    reset_discovery_scans();
    assert!(
        store
            .sync_catalog(
                &cat_v1,
                &roots_v1,
                Some(&mounts),
                Some(&exclusion_v1),
                "b3b:v1",
                Some(&base_v1),
            )
            .expect("noop")
            .is_none()
    );
    assert_eq!(discovery_scans().total(), 0);
    assert_eq!(cat_v1.revisions_calls.get(), 0);
    assert_eq!(cat_v1.index_calls.get(), 0);

    // Gen 2: 1-doc content edit with unchanged aliases -> strictly O(1), zero scans.
    let mut v2 = v1.clone();
    v2.insert(
        "keep.md".to_owned(),
        std::sync::Arc::new(model::build(
            "---\ntype: note\nstatus: Done\n---\n# Keep\n\nShared paragraph.\n\nUpdated line linking [[alpha]] and [[target]].\n"
                .to_owned(),
            syntax::parse(
                "---\ntype: note\nstatus: Done\n---\n# Keep\n\nShared paragraph.\n\nUpdated line linking [[alpha]] and [[target]].\n",
            ),
        )),
    );
    let cat_v2 = DeltaCatalog::new(&v2, "b3b:v2").with_delta("b3b:v1", &["keep.md"]);
    let roots_v2 = RootedCatalog::ambient(&cat_v2).with_root(remote_name.clone(), &remote_cat_v1);
    reset_discovery_scans();
    let c2 = store
        .sync_catalog(
            &cat_v2,
            &roots_v2,
            Some(&mounts),
            Some(&exclusion_v1),
            "b3b:v2",
            Some(&base_v1),
        )
        .expect("gen 2")
        .expect("appended");
    assert_eq!(
        (c2.generation, c2.added, c2.changed, c2.removed),
        (2, 0, 1, 0)
    );
    assert_eq!(
        discovery_scans().total(),
        0,
        "warm 1-doc edit runs 0 discovery scans"
    );
    assert_eq!(
        cat_v2.revisions_calls.get(),
        0,
        "delta path never walks revisions()"
    );
    assert_rooted_surface_matches_fresh(
        &store,
        &v2,
        &remote_name,
        &remote_v1,
        &mounts,
        Some(&base_v1),
        Some(&exclusion_v1),
    );

    // Gen 3: alias change on `target.md` (drops `beta`, adds `gamma`) -> `a.md`
    // (which links `[[beta]]`) must be re-projected via in-memory link_index with 0 scans!
    let mut v3 = v2.clone();
    let raw_target_v3 = "---\ntype: note\naliases: [gamma]\n---\n# Target\n\nShared paragraph.\n";
    v3.insert(
        "target.md".to_owned(),
        std::sync::Arc::new(model::build(
            raw_target_v3.to_owned(),
            syntax::parse(raw_target_v3),
        )),
    );
    let cat_v3 = DeltaCatalog::new(&v3, "b3b:v3").with_delta("b3b:v2", &["target.md"]);
    let roots_v3 = RootedCatalog::ambient(&cat_v3).with_root(remote_name.clone(), &remote_cat_v1);
    reset_discovery_scans();
    let c3 = store
        .sync_catalog(
            &cat_v3,
            &roots_v3,
            Some(&mounts),
            Some(&exclusion_v1),
            "b3b:v3",
            Some(&base_v1),
        )
        .expect("gen 3")
        .expect("appended");
    assert_eq!(
        (c3.generation, c3.added, c3.changed, c3.removed),
        (3, 0, 2, 0)
    );
    assert_eq!(discovery_scans().total(), 0);
    assert_eq!(cat_v3.revisions_calls.get(), 0);
    assert_rooted_surface_matches_fresh(
        &store,
        &v3,
        &remote_name,
        &remote_v1,
        &mounts,
        Some(&base_v1),
        Some(&exclusion_v1),
    );

    // Gen 4: rename `target.md` -> `sub/target.md` and add duplicate `dup/target.md`
    // (moves frontmatter_link, body link, and lock resolution + candidates!).
    let mut v4 = v3.clone();
    let moved_doc = v4.remove("target.md").expect("target");
    v4.insert("sub/target.md".to_owned(), moved_doc);
    let raw_dup = "# Dup Target\n";
    v4.insert(
        "dup/target.md".to_owned(),
        std::sync::Arc::new(model::build(raw_dup.to_owned(), syntax::parse(raw_dup))),
    );
    let cat_v4 = DeltaCatalog::new(&v4, "b3b:v4")
        .with_delta("b3b:v3", &["target.md", "sub/target.md", "dup/target.md"]);
    let roots_v4 = RootedCatalog::ambient(&cat_v4).with_root(remote_name.clone(), &remote_cat_v1);
    reset_discovery_scans();
    let c4 = store
        .sync_catalog(
            &cat_v4,
            &roots_v4,
            Some(&mounts),
            Some(&exclusion_v1),
            "b3b:v4",
            Some(&base_v1),
        )
        .expect("gen 4")
        .expect("appended");
    assert_eq!((c4.generation, c4.added, c4.removed), (4, 2, 1));
    assert_eq!(discovery_scans().total(), 0);
    assert_eq!(cat_v4.revisions_calls.get(), 0);
    assert_rooted_surface_matches_fresh(
        &store,
        &v4,
        &remote_name,
        &remote_v1,
        &mounts,
        Some(&base_v1),
        Some(&exclusion_v1),
    );

    // Gen 5: mounted root `b` removes `remote.md` while ambient fingerprint is UNCHANGED!
    let remote_v2 = tests::corpus(&[("other.md", "# Other\n")]);
    let remote_cat_v2 = DeltaCatalog::new(&remote_v2, "b3b:remote-v2");
    let roots_v4_r2 =
        RootedCatalog::ambient(&cat_v4).with_root(remote_name.clone(), &remote_cat_v2);
    cat_v4.reset_counts();
    reset_discovery_scans();
    let c5 = store
        .sync_catalog(
            &cat_v4,
            &roots_v4_r2,
            Some(&mounts),
            Some(&exclusion_v1),
            "b3b:v4",
            Some(&base_v1),
        )
        .expect("gen 5")
        .expect("rooted motion appended");
    assert_eq!(
        (c5.generation, c5.added, c5.changed, c5.removed),
        (5, 0, 1, 0)
    );
    assert_eq!(discovery_scans().total(), 0);
    assert_rooted_surface_matches_fresh(
        &store,
        &v4,
        &remote_name,
        &remote_v2,
        &mounts,
        Some(&base_v1),
        Some(&exclusion_v1),
    );

    // Gen 6: `.base` file removed -> `a.md`'s `exclusion` / `exclusion_path` must clear!
    let base_v2_members: Vec<BaseMember> = Vec::new();
    let base_v2 = BaseWalk {
        members: &base_v2_members,
        fold: "bf:empty",
    };
    let exclusion_v2 = |_: &str| None;
    let c6 = store
        .sync_catalog(
            &cat_v4,
            &roots_v4_r2,
            Some(&mounts),
            Some(&exclusion_v2),
            "b3b:v4",
            Some(&base_v2),
        )
        .expect("gen 6")
        .expect("base removal appended");
    assert_eq!(c6.generation, 6);
    assert_rooted_surface_matches_fresh(
        &store,
        &v4,
        &remote_name,
        &remote_v2,
        &mounts,
        Some(&base_v2),
        Some(&exclusion_v2),
    );

    // Gen 7: reopen existing cache from disk -> first append lazily loads
    // manifest once, then second append runs with 0 discovery scans and 0
    // revisions() calls!
    drop(store);
    let mut reopened = SqlStore::open(&file).expect("reopen");
    let mut v5 = v4.clone();
    let raw_keep_v5 = "# Keep\n\nReopen edit 1.\n";
    v5.insert(
        "keep.md".to_owned(),
        std::sync::Arc::new(model::build(
            raw_keep_v5.to_owned(),
            syntax::parse(raw_keep_v5),
        )),
    );
    let cat_v5 = DeltaCatalog::new(&v5, "b3b:v5").with_delta("b3b:v4", &["keep.md"]);
    let roots_v5 = RootedCatalog::ambient(&cat_v5).with_root(remote_name.clone(), &remote_cat_v2);
    reopened
        .sync_catalog(
            &cat_v5,
            &roots_v5,
            Some(&mounts),
            Some(&exclusion_v2),
            "b3b:v5",
            Some(&base_v2),
        )
        .expect("reopen edit 1")
        .expect("appended");
    assert_rooted_surface_matches_fresh(
        &reopened,
        &v5,
        &remote_name,
        &remote_v2,
        &mounts,
        Some(&base_v2),
        Some(&exclusion_v2),
    );

    let mut v6 = v5.clone();
    let raw_keep_v6 = "# Keep\n\nReopen edit 2.\n";
    v6.insert(
        "keep.md".to_owned(),
        std::sync::Arc::new(model::build(
            raw_keep_v6.to_owned(),
            syntax::parse(raw_keep_v6),
        )),
    );
    let cat_v6 = DeltaCatalog::new(&v6, "b3b:v6").with_delta("b3b:v5", &["keep.md"]);
    let roots_v6 = RootedCatalog::ambient(&cat_v6).with_root(remote_name.clone(), &remote_cat_v2);
    reset_discovery_scans();
    reopened
        .sync_catalog(
            &cat_v6,
            &roots_v6,
            Some(&mounts),
            Some(&exclusion_v2),
            "b3b:v6",
            Some(&base_v2),
        )
        .expect("reopen edit 2")
        .expect("appended");
    assert_eq!(
        discovery_scans().total(),
        0,
        "after warm-up on reopen, subsequent edits run 0 discovery scans"
    );
    assert_eq!(cat_v6.revisions_calls.get(), 0);
    assert_rooted_surface_matches_fresh(
        &reopened,
        &v6,
        &remote_name,
        &remote_v2,
        &mounts,
        Some(&base_v2),
        Some(&exclusion_v2),
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn large_corpus_one_doc_append_is_o_changed_with_zero_corpus_scans() {
    const N: usize = 2_000;
    let mut docs = model::Docs::new();
    for i in 0..N {
        let path = format!("agents/a{i:05}/card.md");
        let raw = format!(
            "---\ntype: agent\nstatus: Active\nsession: s-{}\n---\n# Card {i}\n\nLinks to [[hub]] and [[a{:05}]].\n\n## Notes\n\nBody chunk {i}.\n",
            i % 10,
            (i + 1) % N,
        );
        let parsed = syntax::parse(&raw);
        docs.insert(path, std::sync::Arc::new(model::build(raw, parsed)));
    }
    let hub_raw = "---\ntype: index\n---\n# Hub\n\nCentral page.\n";
    docs.insert(
        "hub.md".to_owned(),
        std::sync::Arc::new(model::build(hub_raw.to_owned(), syntax::parse(hub_raw))),
    );

    let dir = tempfile::tempdir().expect("tmpdir");
    let mut store = SqlStore::open(&tests::tmp_store(&dir)).expect("open");

    let cat_v1 = DeltaCatalog::new(&docs, "b3b:scale-v1");
    let roots_v1 = RootedCatalog::ambient(&cat_v1);
    store
        .sync_catalog(&cat_v1, &roots_v1, None, None, "b3b:scale-v1", None)
        .expect("cold build")
        .expect("gen 1");

    // 1-doc edit on a 2,001-doc corpus.
    let mut docs_v2 = docs.clone();
    let edited_path = "agents/a00042/card.md";
    let edited_raw = "---\ntype: agent\nstatus: Done\nsession: s-2\n---\n# Card 42\n\nLinks to [[hub]] and [[a00043]].\n\n## Notes\n\nUpdated body chunk 42.\n";
    docs_v2.insert(
        edited_path.to_owned(),
        std::sync::Arc::new(model::build(
            edited_raw.to_owned(),
            syntax::parse(edited_raw),
        )),
    );
    let cat_v2 =
        DeltaCatalog::new(&docs_v2, "b3b:scale-v2").with_delta("b3b:scale-v1", &[edited_path]);
    let roots_v2 = RootedCatalog::ambient(&cat_v2);
    reset_discovery_scans();
    let counts = store
        .sync_catalog(&cat_v2, &roots_v2, None, None, "b3b:scale-v2", None)
        .expect("1-doc edit")
        .expect("gen 2");
    assert_eq!(
        (
            counts.generation,
            counts.added,
            counts.changed,
            counts.removed
        ),
        (2, 0, 1, 0)
    );
    assert_eq!(
        discovery_scans().total(),
        0,
        "1-doc edit on {N}-doc corpus must execute 0 discovery SQL scans"
    );
    assert_eq!(
        cat_v2.revisions_calls.get(),
        0,
        "1-doc edit must not walk all {N} revisions"
    );
    assert!(
        cat_v2.revision_calls.get() <= 8,
        "revision lookups must be O(1), got {}",
        cat_v2.revision_calls.get()
    );
    assert!(
        cat_v2.pin_calls.get() <= 4,
        "document pins must be O(1), got {}",
        cat_v2.pin_calls.get()
    );

    // 1-doc add that 0 existing docs link to -> still 0 SQL scans and O(1) calls!
    let mut docs_v3 = docs_v2.clone();
    let added_path = "agents/brand-new/card.md";
    let added_raw = "---\ntype: agent\nstatus: Active\n---\n# Brand New\n\nFresh content.\n";
    docs_v3.insert(
        added_path.to_owned(),
        std::sync::Arc::new(model::build(added_raw.to_owned(), syntax::parse(added_raw))),
    );
    let cat_v3 =
        DeltaCatalog::new(&docs_v3, "b3b:scale-v3").with_delta("b3b:scale-v2", &[added_path]);
    let roots_v3 = RootedCatalog::ambient(&cat_v3);
    reset_discovery_scans();
    let counts = store
        .sync_catalog(&cat_v3, &roots_v3, None, None, "b3b:scale-v3", None)
        .expect("1-doc add")
        .expect("gen 3");
    assert_eq!(
        (
            counts.generation,
            counts.added,
            counts.changed,
            counts.removed
        ),
        (3, 1, 0, 0)
    );
    assert_eq!(discovery_scans().total(), 0);
    assert_eq!(cat_v3.revisions_calls.get(), 0);
    assert!(cat_v3.revision_calls.get() <= 8);
    assert!(cat_v3.pin_calls.get() <= 4);

    // 1-doc delete -> still 0 SQL scans and O(1) calls!
    let mut docs_v4 = docs_v3.clone();
    docs_v4.remove(added_path);
    let cat_v4 =
        DeltaCatalog::new(&docs_v4, "b3b:scale-v4").with_delta("b3b:scale-v3", &[added_path]);
    let roots_v4 = RootedCatalog::ambient(&cat_v4);
    reset_discovery_scans();
    let counts = store
        .sync_catalog(&cat_v4, &roots_v4, None, None, "b3b:scale-v4", None)
        .expect("1-doc delete")
        .expect("gen 4");
    assert_eq!(
        (
            counts.generation,
            counts.added,
            counts.changed,
            counts.removed
        ),
        (4, 0, 0, 1)
    );
    assert_eq!(discovery_scans().total(), 0);
    assert_eq!(cat_v4.revisions_calls.get(), 0);
    assert!(cat_v4.revision_calls.get() <= 8);
    assert_eq!(cat_v4.pin_calls.get(), 0);

    // Verify exact query results for edited and removed docs.
    let status: String = store
        .connection()
        .query_row(
            "SELECT status FROM record WHERE path = ?",
            [edited_path],
            |r| r.get(0),
        )
        .expect("edited record");
    assert_eq!(status, "Done");
    let doc_count: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM doc", [], |r| r.get(0))
        .expect("doc count");
    assert_eq!(doc_count, i64::try_from(N + 1).unwrap());
}

/// Synthetic 20,000-doc scale benchmark (run with `--release -- --ignored --nocapture`):
/// measures warm O(changed) append latency vs a cold-manifest reopen fallback on the
/// exact same 20k-doc `DuckDB` store.
#[test]
#[ignore = "manual release-mode scale benchmark"]
#[allow(clippy::too_many_lines)]
fn scale_bench_20k_docs() {
    use std::time::Instant;

    const N: usize = 20_000;
    let mut docs = model::Docs::new();
    for i in 0..N {
        let path = format!("agents/a{i:05}/card.md");
        let raw = format!(
            "---\ntype: agent\nstatus: Active\nowner: \"[[hub]]\"\nsession: s-{}\n---\n# Card {i}\n\nLinks to [[hub]] and [[a{:05}]].\n\n## Notes\n\nBody chunk {i}.\n",
            i % 20,
            (i + 1) % N,
        );
        let parsed = syntax::parse(&raw);
        docs.insert(path, std::sync::Arc::new(model::build(raw, parsed)));
    }
    let hub_raw = "---\ntype: index\n---\n# Hub\n\nCentral page.\n";
    docs.insert(
        "hub.md".to_owned(),
        std::sync::Arc::new(model::build(hub_raw.to_owned(), syntax::parse(hub_raw))),
    );

    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let mut store = SqlStore::open(&file).expect("open");

    let cat_v1 = DeltaCatalog::new(&docs, "b3b:bench-v1");
    let roots_v1 = RootedCatalog::ambient(&cat_v1);
    let t_cold = Instant::now();
    store
        .sync_catalog(&cat_v1, &roots_v1, None, None, "b3b:bench-v1", None)
        .expect("cold build")
        .expect("gen 1");
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    // Warm no-op (median of 5)
    let mut noop_ms = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        assert!(
            store
                .sync_catalog(&cat_v1, &roots_v1, None, None, "b3b:bench-v1", None)
                .expect("noop")
                .is_none()
        );
        noop_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Warm 1-doc edit (5 rounds)
    let mut docs_cur = docs.clone();
    let mut prev_fp = "b3b:bench-v1".to_owned();
    let mut edit_ms = Vec::new();
    for round in 0..5 {
        let edited_path = "agents/a00042/card.md";
        let raw = format!(
            "---\ntype: agent\nstatus: Round{round}\nowner: \"[[hub]]\"\nsession: s-2\n---\n# Card 42\n\nLinks to [[hub]] and [[a00043]].\n\n## Notes\n\nUpdated body chunk round {round}.\n"
        );
        docs_cur.insert(
            edited_path.to_owned(),
            std::sync::Arc::new(model::build(raw.clone(), syntax::parse(&raw))),
        );
        let fp = format!("b3b:bench-edit-{round}");
        let cat = DeltaCatalog::new(&docs_cur, &fp).with_delta(&prev_fp, &[edited_path]);
        // Mirror WorkspaceEngine, which already holds a warm Arc<CorpusIndex>.
        let _ = cat.index();
        let roots = RootedCatalog::ambient(&cat);
        reset_discovery_scans();
        let t = Instant::now();
        store
            .sync_catalog(&cat, &roots, None, None, &fp, None)
            .expect("edit")
            .expect("appended");
        edit_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(discovery_scans().total(), 0);
        assert_eq!(cat.revisions_calls.get(), 0);
        prev_fp = fp;
    }

    // Warm 1-doc add + 1-doc delete
    let added_path = "agents/new-bench/card.md";
    let added_raw = "---\ntype: agent\nstatus: Active\n---\n# New Bench\n\nBody.\n";
    docs_cur.insert(
        added_path.to_owned(),
        std::sync::Arc::new(model::build(added_raw.to_owned(), syntax::parse(added_raw))),
    );
    let fp_add = "b3b:bench-add";
    let cat_add = DeltaCatalog::new(&docs_cur, fp_add).with_delta(&prev_fp, &[added_path]);
    let _ = cat_add.index();
    let roots_add = RootedCatalog::ambient(&cat_add);
    reset_discovery_scans();
    let t_add = Instant::now();
    store
        .sync_catalog(&cat_add, &roots_add, None, None, fp_add, None)
        .expect("add")
        .expect("appended");
    let add_ms = t_add.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(discovery_scans().total(), 0);

    docs_cur.remove(added_path);
    let fp_del = "b3b:bench-del";
    let cat_del = DeltaCatalog::new(&docs_cur, fp_del).with_delta(fp_add, &[added_path]);
    let _ = cat_del.index();
    let roots_del = RootedCatalog::ambient(&cat_del);
    reset_discovery_scans();
    let t_del = Instant::now();
    store
        .sync_catalog(&cat_del, &roots_del, None, None, fp_del, None)
        .expect("del")
        .expect("appended");
    let del_ms = t_del.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(discovery_scans().total(), 0);

    // Warm 1-doc edit WITHOUT delta chain (fallback full revisions diff)
    let raw_fb = "---\ntype: agent\nstatus: Fallback\nowner: \"[[hub]]\"\nsession: s-2\n---\n# Card 42\n\nLinks to [[hub]] and [[a00043]].\n\n## Notes\n\nFallback edit.\n";
    docs_cur.insert(
        "agents/a00042/card.md".to_owned(),
        std::sync::Arc::new(model::build(raw_fb.to_owned(), syntax::parse(raw_fb))),
    );
    let cat_fb = DeltaCatalog::new(&docs_cur, "b3b:bench-fb");
    let _ = cat_fb.index();
    let roots_fb = RootedCatalog::ambient(&cat_fb);
    let t_fb = Instant::now();
    store
        .sync_catalog(&cat_fb, &roots_fb, None, None, "b3b:bench-fb", None)
        .expect("fb")
        .expect("appended");
    let fb_ms = t_fb.elapsed().as_secs_f64() * 1000.0;

    // Baseline comparison: what the old per-append DuckDB discovery scans alone
    // cost on this exact same 20k-doc cache file.
    let t_old_scans = Instant::now();
    let _: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM frontmatter WHERE key IN ('alias','aliases')",
            [],
            |r| r.get(0),
        )
        .expect("alias scan");
    let _: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM link WHERE kind IN ('wikilink','embed') AND contains(target_raw, ':')",
            [],
            |r| r.get(0),
        )
        .expect("rooted scan");
    let _: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM base", [], |r| r.get(0))
        .expect("base scan");
    let _: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM hist.body_text WHERE body_key IN ('deadbeef')",
            [],
            |r| r.get(0),
        )
        .expect("body_key scan");
    let old_scans_ms = t_old_scans.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "BENCH_20K: cold_build_ms={cold_ms:.1} noop_ms={noop_ms:?} edit_ms={edit_ms:?} add_ms={add_ms:.2} del_ms={del_ms:.2} fallback_full_diff_ms={fb_ms:.2} old_discovery_scans_alone_ms={old_scans_ms:.1}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn superseded_ledger_tracks_edits_tombstones_readds_bases_and_pinned_overlay() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let mut store = SqlStore::open(&file).expect("open");

    let doc = |raw: &str| std::sync::Arc::new(model::build(raw.to_owned(), syntax::parse(raw)));
    let base_member = |path: &str, raw: &str| BaseMember {
        path: path.to_owned(),
        bytes: Ok(raw.as_bytes().to_vec()),
    };
    let assert_matches = |store: &SqlStore, docs: &model::Docs, base: Option<&BaseWalk<'_>>| {
        let corpus = model::RootedCorpus::ambient(docs);
        let mounts = addr::MountSet::default();
        let fresh = crate::build_memory_rooted(docs, &corpus, &mounts, "b3b:fresh", None, base)
            .expect("fresh build");
        assert_eq!(
            tests::surface_digests(store.connection()),
            tests::surface_digests(&fresh),
            "store surface diverged from fresh build"
        );
    };
    let sync = |store: &mut SqlStore, docs: &model::Docs, fp: &str, base: Option<&BaseWalk<'_>>| {
        let corpus = model::RootedCorpus::ambient(docs);
        store
            .sync(docs, &corpus, None, None, fp, base)
            .expect("sync");
    };
    let query_superseded = |store: &SqlStore, table: &str| -> Vec<(String, i64, i64)> {
        let mut stmt = store
            .connection()
            .prepare(&format!(
                "SELECT path, gen, superseded_at FROM hist.{table} ORDER BY path, gen"
            ))
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    };

    // Gen 1: cold build with four docs (including rich c.md with links,
    // dangling wikilink, lock block, tags, tasks, body, and f.md with a
    // strict-YAML frontmatter fault) and one .base with both views and formulas.
    let mut docs = model::Docs::new();
    docs.insert(
        "a.md".to_owned(),
        doc("---\ntype: task\nstatus: Open\n---\n# A1\n"),
    );
    docs.insert(
        "b.md".to_owned(),
        doc("---\ntype: note\nstatus: Live\n---\n# B1\n"),
    );
    let lock_block = |fp: &str| {
        let mut l = lock::Lock::new();
        l.upsert_pin(lock::PinEntry::new(
            "a",
            "blob1",
            lock::Selector::Path(Vec::new()),
            fp,
        ));
        lock::render(&l)
    };
    docs.insert(
        "c.md".to_owned(),
        doc(&format!(
            "---\ntype: task\nstatus: Active\nowner: \"[[a]]\"\ntags: [alpha]\n---\n# C1\nSee [[a]] [[missing-v1]] #inline\n- [ ] task one\n\n{}\nBody v1\n",
            lock_block("fp1.span2.b3.0000000000000000")
        )),
    );
    docs.insert("f.md".to_owned(), doc("---\nfoo: [unclosed\n---\n# F1\n"));
    let b1 = vec![base_member(
        "v.base",
        "formulas:\n  score: \"1 + 1\"\nviews:\n  - type: table\n    name: V1\n",
    )];
    let walk1 = BaseWalk {
        members: &b1,
        fold: "base:1",
    };
    sync(&mut store, &docs, "b3b:1", Some(&walk1));
    assert_eq!(query_superseded(&store, "doc_superseded"), Vec::new());
    assert_eq!(query_superseded(&store, "base_superseded"), Vec::new());
    assert_matches(&store, &docs, Some(&walk1));

    // Gen 2: edit a.md, c.md, and f.md, delete b.md (tombstone), edit v.base (views + formulas).
    docs.insert(
        "a.md".to_owned(),
        doc("---\ntype: task\nstatus: Done\n---\n# A2\n"),
    );
    docs.insert(
        "c.md".to_owned(),
        doc(&format!(
            "---\ntype: task\nstatus: Review\nowner: \"[[a]]\"\ntags: [beta]\n---\n# C2\nSee [[a]] [[missing-v2]] #inline2\n- [x] task two\n\n{}\nBody v2\n",
            lock_block("fp1.span2.b3.2222222222222222")
        )),
    );
    docs.insert(
        "f.md".to_owned(),
        doc("---\nbar: [still-unclosed\n---\n# F2\n"),
    );
    docs.remove("b.md");
    let b2 = vec![base_member(
        "v.base",
        "formulas:\n  score: \"2 + 2\"\nviews:\n  - type: table\n    name: V2\n",
    )];
    let walk2 = BaseWalk {
        members: &b2,
        fold: "base:2",
    };
    sync(&mut store, &docs, "b3b:2", Some(&walk2));
    for surface in ["lock", "frontmatter_fault", "dangling"] {
        let n: i64 = store
            .connection()
            .query_row(&format!("SELECT count(*) FROM {surface}"), [], |r| r.get(0))
            .expect("count surface");
        assert!(n > 0, "expected non-empty {surface} rows in gen 2");
    }
    assert_eq!(
        query_superseded(&store, "doc_superseded"),
        vec![
            ("a.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 1, 2),
            ("c.md".to_owned(), 1, 2),
            ("f.md".to_owned(), 1, 2),
        ]
    );
    assert_eq!(
        query_superseded(&store, "base_superseded"),
        vec![("v.base".to_owned(), 1, 2)]
    );
    assert_matches(&store, &docs, Some(&walk2));

    // Pin a SqlOverlay at gen 2 (overlaying a.md only; c.md is NOT overlaid so
    // every doc child view's ANTI JOIN _ov_doc_superseded + gen <= pinned_gen is
    // exercised against gen-3 mutations) BEFORE gen 3 commits.
    let read_g2 = store.begin_read().expect("begin_read g2");
    assert_eq!(read_g2.pinned_gen(), 2);
    let mut pending = BTreeMap::new();
    pending.insert(
        "a.md".to_owned(),
        doc("---\ntype: task\nstatus: Pending\n---\n# A-Overlay\n"),
    );
    let mut index_docs = docs.clone();
    index_docs.insert("a.md".to_owned(), pending["a.md"].clone());
    let ov_index = crate::corpus_index(&index_docs);
    let ov_corpus = model::RootedCorpus::ambient(&index_docs);
    let mut overlay_g2 = read_g2
        .open_overlay(&pending, &ov_index, &ov_corpus, None, None)
        .expect("open_overlay");
    let expected_overlay_digests = {
        let mounts = addr::MountSet::default();
        let fresh = crate::build_memory_rooted(
            &index_docs,
            &ov_corpus,
            &mounts,
            "b3b:ov",
            None,
            Some(&walk2),
        )
        .expect("fresh overlay");
        tests::surface_digests(&fresh)
    };

    // Gen 3: re-add b.md (superseding its gen-2 tombstone!), edit c.md and f.md again, and delete v.base.
    docs.insert(
        "b.md".to_owned(),
        doc("---\ntype: note\nstatus: Reborn\n---\n# B3\n"),
    );
    docs.insert(
        "c.md".to_owned(),
        doc("---\ntype: task\nstatus: Closed\ntags: [gamma]\n---\n# C3\nBody v3\n"),
    );
    docs.insert("f.md".to_owned(), doc("---\ntype: note\n---\n# F3 fixed\n"));
    let b3: Vec<BaseMember> = Vec::new();
    let walk3 = BaseWalk {
        members: &b3,
        fold: "base:3",
    };
    sync(&mut store, &docs, "b3b:3", Some(&walk3));
    assert_eq!(
        query_superseded(&store, "doc_superseded"),
        vec![
            ("a.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 2, 3),
            ("c.md".to_owned(), 1, 2),
            ("c.md".to_owned(), 2, 3),
            ("f.md".to_owned(), 1, 2),
            ("f.md".to_owned(), 2, 3),
        ],
        "re-adding a tombstoned doc must supersede its tombstone row"
    );
    assert_eq!(
        query_superseded(&store, "base_superseded"),
        vec![("v.base".to_owned(), 1, 2), ("v.base".to_owned(), 2, 3)]
    );
    assert_matches(&store, &docs, Some(&walk3));

    // All 18 overlay views must match the pinned gen-2 + pending state despite
    // gen-3 commits (a.md overlaid, b.md tombstoned, non-overlaid c.md at gen 2,
    // v.base at V2 + score 2+2).
    let actual_overlay_digests = overlay_g2
        .query_with("SELECT 1", |conn, _| Ok(tests::surface_digests(conn)))
        .expect("overlay")
        .expect("digests ok");
    assert_eq!(
        actual_overlay_digests, expected_overlay_digests,
        "all 18 pinned gen-2 overlay views must match gen-2 + pending state after gen-3 commits"
    );
    drop(overlay_g2);
    drop(read_g2);

    // Close and reopen so DocManifest::load rebuilds latest_gen/base_latest_gen from disk.
    drop(store);
    let mut store = SqlStore::open(&file).expect("reopen");

    // Gen 4: re-add tombstoned v.base and remove b.md again.
    docs.remove("b.md");
    let b4 = vec![base_member(
        "v.base",
        "formulas:\n  score: \"4 + 4\"\nviews:\n  - type: table\n    name: V4\n",
    )];
    let walk4 = BaseWalk {
        members: &b4,
        fold: "base:4",
    };
    sync(&mut store, &docs, "b3b:4", Some(&walk4));
    assert_eq!(
        query_superseded(&store, "doc_superseded"),
        vec![
            ("a.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 2, 3),
            ("b.md".to_owned(), 3, 4),
            ("c.md".to_owned(), 1, 2),
            ("c.md".to_owned(), 2, 3),
            ("f.md".to_owned(), 1, 2),
            ("f.md".to_owned(), 2, 3),
        ]
    );
    assert_eq!(
        query_superseded(&store, "base_superseded"),
        vec![
            ("v.base".to_owned(), 1, 2),
            ("v.base".to_owned(), 2, 3),
            ("v.base".to_owned(), 3, 4),
        ],
        "re-adding a tombstoned base after reopen must supersede its tombstone row"
    );
    assert_matches(&store, &docs, Some(&walk4));
}

#[test]
#[allow(clippy::too_many_lines)]
fn in_place_v17_migration_backfills_superseded_and_replaces_views_idempotently() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let doc = |raw: &str| std::sync::Arc::new(model::build(raw.to_owned(), syntax::parse(raw)));
    let base_member = |path: &str, raw: &str| BaseMember {
        path: path.to_owned(),
        bytes: Ok(raw.as_bytes().to_vec()),
    };
    let sync = |store: &mut SqlStore, docs: &model::Docs, fp: &str, base: Option<&BaseWalk<'_>>| {
        let corpus = model::RootedCorpus::ambient(docs);
        store
            .sync(docs, &corpus, None, None, fp, base)
            .expect("sync");
    };
    let fresh_digests = |docs: &model::Docs, base: Option<&BaseWalk<'_>>| {
        let corpus = model::RootedCorpus::ambient(docs);
        let mounts = addr::MountSet::default();
        let fresh = crate::build_memory_rooted(docs, &corpus, &mounts, "b3b:fresh", None, base)
            .expect("fresh");
        tests::surface_digests(&fresh)
    };

    let mut docs = model::Docs::new();
    docs.insert("a.md".to_owned(), doc("---\ntype: task\n---\n# A1\n"));
    docs.insert("b.md".to_owned(), doc("---\ntype: note\n---\n# B1\n"));
    docs.insert("d.md".to_owned(), doc("---\ntype: note\n---\n# D1\n"));
    let b1 = vec![
        base_member(
            "v.base",
            "formulas:\n  f1: \"1\"\nviews:\n  - type: table\n    name: V1\n",
        ),
        base_member(
            "gone.base",
            "formulas:\n  g1: \"1\"\nviews:\n  - type: table\n    name: G1\n",
        ),
    ];
    let walk1 = BaseWalk {
        members: &b1,
        fold: "base:1",
    };
    {
        let mut store = SqlStore::open(&file).expect("open");
        sync(&mut store, &docs, "b3b:1", Some(&walk1));

        docs.insert(
            "a.md".to_owned(),
            doc("---\ntype: task\nstatus: Done\n---\n# A2\n"),
        );
        docs.remove("b.md");
        docs.remove("d.md");
        let b2 = vec![base_member(
            "v.base",
            "formulas:\n  f1: \"2\"\nviews:\n  - type: table\n    name: V2\n",
        )];
        let walk2 = BaseWalk {
            members: &b2,
            fold: "base:2",
        };
        sync(&mut store, &docs, "b3b:2", Some(&walk2));

        docs.insert(
            "b.md".to_owned(),
            doc("---\ntype: note\nstatus: Reborn\n---\n# B3\n"),
        );
        // Leave d.md and gone.base tombstoned across the v17 -> v18 upgrade.
        sync(&mut store, &docs, "b3b:3", Some(&walk2));
    }

    // Rewrite the cache back to the full pre-PR-494 v17 QUALIFY/SEMI-JOIN schema
    // across all 15 latest views + main.record + v17 pin rows.
    {
        let raw = duckdb::Connection::open(&file).expect("raw open");
        raw.execute_batch(
            "CREATE OR REPLACE VIEW hist.doc_latest AS \
                 SELECT * FROM hist.doc \
                 QUALIFY row_number() OVER (PARTITION BY path ORDER BY gen DESC) = 1; \
             CREATE OR REPLACE VIEW main.doc AS \
                 SELECT path, file_rev, line_count, bytes FROM hist.doc_latest WHERE NOT tombstone; \
             CREATE OR REPLACE VIEW main.frontmatter AS \
                 SELECT f.path, f.ord, f.key, f.value, f.span_start, f.span_end, f.node_rev, f.prop_rev \
                 FROM hist.frontmatter f SEMI JOIN hist.doc_latest d ON f.path = d.path AND f.gen = d.gen; \
             CREATE OR REPLACE VIEW main.section AS \
                 SELECT s.path, s.node_seq, s.hpath, s.n, s.heading, s.level, s.node_rev, s.span_start, s.span_end \
                 FROM hist.section s SEMI JOIN hist.doc_latest d ON s.path = d.path AND s.gen = d.gen; \
             CREATE OR REPLACE VIEW main.link AS \
                 SELECT l.src_path, l.seq, l.kind, l.target_raw, l.heading, l.block, l.alias, \
                        l.dest_path, l.dest_root, l.dest_root_path, l.exclusion, l.exclusion_path, \
                        (l.dest_path IS NOT NULL OR l.dest_root IS NOT NULL) AS resolved, \
                        l.span_start, l.span_end, l.node_rev, l.candidates \
                 FROM hist.link l SEMI JOIN hist.doc_latest d ON l.src_path = d.path AND l.gen = d.gen; \
             CREATE OR REPLACE VIEW main.frontmatter_link AS \
                 SELECT f.src_path, f.seq, f.key, f.target_raw, f.dest_path, f.candidates \
                 FROM hist.frontmatter_link f SEMI JOIN hist.doc_latest d ON f.src_path = d.path AND f.gen = d.gen; \
             CREATE OR REPLACE VIEW main.lock AS \
                 SELECT l.src_path, l.seq, l.object, l.dest_path, l.arm, l.selector, l.hpath, l.fingerprint, l.hash \
                 FROM hist.lock l SEMI JOIN hist.doc_latest d ON l.src_path = d.path AND l.gen = d.gen; \
             CREATE OR REPLACE VIEW main.tag AS \
                 SELECT t.path, t.seq, t.tag, t.span_start, t.span_end, t.node_rev \
                 FROM hist.tag t SEMI JOIN hist.doc_latest d ON t.path = d.path AND t.gen = d.gen; \
             CREATE OR REPLACE VIEW main.frontmatter_tag AS \
                 SELECT f.path, f.seq, f.tag, f.key, f.span_start, f.span_end, f.node_rev \
                 FROM hist.frontmatter_tag f SEMI JOIN hist.doc_latest d ON f.path = d.path AND f.gen = d.gen; \
             CREATE OR REPLACE VIEW main.frontmatter_fault AS \
                 SELECT f.path, f.line, f.error \
                 FROM hist.frontmatter_fault f SEMI JOIN hist.doc_latest d ON f.path = d.path AND f.gen = d.gen; \
             CREATE OR REPLACE VIEW main.task AS \
                 SELECT t.path, t.seq, t.checked, t.depth, t.section_seq, t.hpath, t.text, t.span_start, t.span_end, t.node_rev \
                 FROM hist.task t SEMI JOIN hist.doc_latest d ON t.path = d.path AND t.gen = d.gen; \
             CREATE OR REPLACE VIEW main.body AS \
                 SELECT b.path, b.seq, b.section_seq, b.hpath, t.text, b.span_start, b.span_end, b.node_rev \
                 FROM hist.body b SEMI JOIN hist.doc_latest d ON b.path = d.path AND b.gen = d.gen \
                 JOIN hist.body_text t USING (body_key); \
             CREATE OR REPLACE VIEW hist.base_latest AS \
                 SELECT * FROM hist.base \
                 QUALIFY row_number() OVER (PARTITION BY path ORDER BY gen DESC) = 1; \
             CREATE OR REPLACE VIEW main.base AS \
                 SELECT path, file_rev, bytes, error, filters, properties, extra FROM hist.base_latest WHERE NOT tombstone; \
             CREATE OR REPLACE VIEW main.base_view AS \
                 SELECT v.path, v.ord, v.name, v.type, v.filters, v.config \
                 FROM hist.base_view v SEMI JOIN hist.base_latest b ON v.path = b.path AND v.gen = b.gen; \
             CREATE OR REPLACE VIEW main.base_formula AS \
                 SELECT f.path, f.ord, f.name, f.expr \
                 FROM hist.base_formula f SEMI JOIN hist.base_latest b ON f.path = b.path AND f.gen = b.gen; \
             CREATE OR REPLACE VIEW main.record AS \
                 SELECT d.path, \
                        max(fm.value) FILTER (fm.key = 'type') AS type, \
                        max(fm.value) FILTER (fm.key = 'status') AS status, \
                        max(fm.value) FILTER (fm.key = 'owner') AS owner, \
                        max(fm.value) FILTER (fm.key = 'session') AS session \
                 FROM main.doc d LEFT JOIN main.frontmatter fm USING (path) GROUP BY d.path; \
             UPDATE hist.pin SET cache_schema_version = 17; \
             INSERT INTO hist.doc SELECT * FROM hist.doc WHERE path = 'a.md' AND gen = 1; \
             DROP TABLE hist.doc_superseded; \
             DROP TABLE hist.base_superseded;",
        )
        .expect("downgrade to pre-superseded v17");
    }

    // Reopen: must upgrade in place v17 -> v18 without rebuilding (fingerprint +
    // base_fold preserved, zero-delta migration pin stamped at gen 4 with
    // cache_schema_version = 18).
    let mut store = SqlStore::open(&file).expect("migrated open");
    let pin = store.pin().expect("pin").expect("pin preserved");
    assert_eq!(pin.generation, 4);
    assert_eq!(pin.fingerprint, "b3b:3");
    assert_eq!(pin.base_fold.as_deref(), Some("base:2"));
    assert_eq!(pin.cache_schema_version, super::CACHE_SCHEMA_VERSION);

    let legacy_views: Vec<String> = {
        let mut stmt = store
            .connection()
            .prepare(
                "SELECT schema_name || '.' || view_name FROM duckdb_views() \
                 WHERE database_name = current_database() \
                   AND view_name != '_meridian_view' \
                   AND (lower(sql) LIKE '%qualify%' OR lower(sql) LIKE '%semi join%')",
            )
            .expect("prepare legacy check");
        stmt.query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    };
    assert!(
        legacy_views.is_empty(),
        "all views outside _meridian_view must be migrated off QUALIFY/SEMI JOIN: {legacy_views:?}"
    );
    let record_sql: String = store
        .connection()
        .query_row(
            "SELECT lower(sql) FROM duckdb_views() \
             WHERE database_name = current_database() AND schema_name = 'main' AND view_name = 'record'",
            [],
            |r| r.get(0),
        )
        .expect("record view sql");
    let record_sql_unquoted = record_sql.replace('"', "");
    assert!(
        record_sql_unquoted.contains("where (key in ('type', 'status', 'owner', 'session'))")
            || record_sql_unquoted.contains("where key in ('type', 'status', 'owner', 'session')"),
        "migrated main.record must pre-filter frontmatter keys before joining: {record_sql}"
    );
    assert!(
        !record_sql.contains("from main.doc d left join main.frontmatter fm using (path)"),
        "migrated main.record must not keep the legacy unpruned join: {record_sql}"
    );

    let doc_sup: Vec<(String, i64, i64)> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT path, gen, superseded_at FROM hist.doc_superseded ORDER BY path, gen")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    };
    assert_eq!(
        doc_sup,
        vec![
            ("a.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 1, 2),
            ("b.md".to_owned(), 2, 3),
            ("d.md".to_owned(), 1, 2),
        ]
    );
    let base_sup: Vec<(String, i64, i64)> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT path, gen, superseded_at FROM hist.base_superseded ORDER BY path, gen")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    };
    assert_eq!(
        base_sup,
        vec![("gone.base".to_owned(), 1, 2), ("v.base".to_owned(), 1, 2)]
    );

    let b2 = vec![base_member(
        "v.base",
        "formulas:\n  f1: \"2\"\nviews:\n  - type: table\n    name: V2\n",
    )];
    let walk2 = BaseWalk {
        members: &b2,
        fold: "base:2",
    };
    assert_eq!(
        tests::surface_digests(store.connection()),
        fresh_digests(&docs, Some(&walk2))
    );

    // Preserved base_fold + fingerprint must make an immediate re-sync a pure no-op.
    let corpus = model::RootedCorpus::ambient(&docs);
    assert!(
        store
            .sync(&docs, &corpus, None, None, "b3b:3", Some(&walk2))
            .expect("noop sync")
            .is_none(),
        "preserved fingerprint and base_fold must prevent a spurious post-migration append"
    );

    // Incremental append after upgrade: re-add the doc and .base that were
    // tombstoned across the v17 -> v18 migration!
    docs.insert(
        "a.md".to_owned(),
        doc("---\ntype: task\nstatus: Closed\n---\n# A4\n"),
    );
    docs.insert(
        "d.md".to_owned(),
        doc("---\ntype: note\nstatus: Back\n---\n# D5\n"),
    );
    let b5 = vec![
        base_member(
            "v.base",
            "formulas:\n  f1: \"2\"\nviews:\n  - type: table\n    name: V2\n",
        ),
        base_member(
            "gone.base",
            "formulas:\n  g1: \"5\"\nviews:\n  - type: table\n    name: G5\n",
        ),
    ];
    let walk5 = BaseWalk {
        members: &b5,
        fold: "base:5",
    };
    sync(&mut store, &docs, "b3b:5", Some(&walk5));
    let expected5 = fresh_digests(&docs, Some(&walk5));
    assert_eq!(tests::surface_digests(store.connection()), expected5);

    // Second reopen sees cache_schema_version == 18 and is a pure no-op (no
    // duplicate migration pin row).
    drop(store);
    let reopened = SqlStore::open(&file).expect("idempotent reopen");
    let pin5 = reopened.pin().expect("pin").expect("some");
    assert_eq!(pin5.generation, 5);
    assert_eq!(pin5.cache_schema_version, super::CACHE_SCHEMA_VERSION);
    assert_eq!(tests::surface_digests(reopened.connection()), expected5);
}

#[test]
fn cold_build_clusters_hist_frontmatter_by_key_path_ord() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let mut store = SqlStore::open(&file).expect("open");
    let doc = |raw: &str| std::sync::Arc::new(model::build(raw.to_owned(), syntax::parse(raw)));

    // 600 docs * 4 keys = 2,400 rows (> 2,048 SQL_ROW_GROUP_SIZE) so clustering
    // spans multiple physical row groups.
    let mut docs = model::Docs::new();
    for i in 0..600 {
        docs.insert(
            format!("doc-{i:04}.md"),
            doc("---\ntype: agent\nstatus: Active\nowner: zt\nabout: cluster test\n---\n# Body\n"),
        );
    }
    let corpus = model::RootedCorpus::ambient(&docs);
    store
        .sync(&docs, &corpus, None, None, "b3b:cluster", None)
        .expect("cold build");

    let rows: Vec<(String, String, u64)> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT key, path, ord FROM hist.frontmatter ORDER BY rowid")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    };
    assert_eq!(rows.len(), 2400);
    let mut sorted = rows.clone();
    sorted.sort();
    assert_eq!(
        rows, sorted,
        "cold-built hist.frontmatter must be physically clustered by (key, path, ord)"
    );

    // Close, reopen, and run a gen-2 incremental append to prove main.frontmatter
    // and main.record view bindings survive DROP+RENAME across reopen.
    drop(store);
    let mut store = SqlStore::open(&file).expect("reopen after clustering");
    docs.insert(
        "doc-0000.md".to_owned(),
        doc("---\ntype: agent\nstatus: Done\nowner: zt\nabout: updated\n---\n# Body2\n"),
    );
    let corpus2 = model::RootedCorpus::ambient(&docs);
    store
        .sync(&docs, &corpus2, None, None, "b3b:cluster-2", None)
        .expect("gen-2 append after clustering");

    let fresh = crate::build_memory(&docs, "b3b:fresh").expect("fresh");
    assert_eq!(
        tests::surface_digests(store.connection()),
        tests::surface_digests(&fresh)
    );
}

#[test]
fn empty_v18_sentinel_protects_downgrade_and_partial_init_recreates() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    {
        let store = SqlStore::open(&file).expect("fresh v18 open");
        assert!(
            store.pin().expect("pin").is_none(),
            "fresh v18 store reports no committed pin"
        );
        let view_rows: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM _meridian_view", [], |r| r.get(0))
            .expect("count _meridian_view");
        assert_eq!(view_rows, 0, "_meridian_view must ignore gen-0 sentinel");
        let (raw_gen, raw_ver): (i64, i64) = store
            .connection()
            .query_row(
                "SELECT gen, cache_schema_version FROM hist.pin ORDER BY gen DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("raw sentinel row");
        assert_eq!((raw_gen, raw_ver), (0, super::CACHE_SCHEMA_VERSION));
    }

    // Reopening the empty v18 file keeps it as Current; gen-1 commit atomically
    // removes gen-0 so hist.pin has exactly one row.
    let mut store = SqlStore::open(&file).expect("reopen empty v18");
    let mut docs = model::Docs::new();
    docs.insert(
        "a.md".to_owned(),
        std::sync::Arc::new(model::build(
            "---\ntype: note\n---\n# A\n".to_owned(),
            syntax::parse("---\ntype: note\n---\n# A\n"),
        )),
    );
    let corpus = model::RootedCorpus::ambient(&docs);
    store
        .sync(&docs, &corpus, None, None, "b3b:g1", None)
        .expect("gen-1 sync");
    let pin_rows: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM hist.pin", [], |r| r.get(0))
        .expect("pin count");
    assert_eq!(pin_rows, 1, "gen-1 commit must replace gen-0 sentinel");
    drop(store);

    // Simulate a partial-init / empty v17 file: empty hist.pin AND missing main.doc view.
    {
        let raw = duckdb::Connection::open(&file).expect("raw open");
        raw.execute_batch("DELETE FROM hist.pin; DROP VIEW main.doc;")
            .expect("corrupt to partial init");
    }
    let repaired = SqlStore::open(&file).expect("reopen partial-init must recreate");
    assert!(repaired.pin().expect("pin").is_none());
    let doc_count: i64 = repaired
        .connection()
        .query_row("SELECT count(*) FROM main.doc", [], |r| r.get(0))
        .expect("recreated main.doc must exist");
    assert_eq!(doc_count, 0);
}

#[test]
fn v17_migration_corrupt_schema_falls_back_to_recreate_and_cluster_failure_rolls_back() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let file = tests::tmp_store(&dir);
    let doc = |raw: &str| std::sync::Arc::new(model::build(raw.to_owned(), syntax::parse(raw)));
    let mut docs = model::Docs::new();
    // >2,048 frontmatter rows so try_cluster_frontmatter_best_effort passes the
    // multi-row-group gate and exercises its blocker-table rollback path.
    for i in 0..600 {
        docs.insert(
            format!("doc-{i:04}.md"),
            doc("---\ntype: note\nstatus: Live\nowner: zt\nsession: s1\n---\n# A\n"),
        );
    }
    {
        let mut store = SqlStore::open(&file).expect("open");
        let corpus = model::RootedCorpus::ambient(&docs);
        store
            .sync(&docs, &corpus, None, None, "b3b:1", None)
            .expect("sync");

        // Pre-create hist._frontmatter_sorted so try_cluster_frontmatter_best_effort
        // fails and must roll back cleanly without damaging hist.frontmatter.
        store
            .connection()
            .execute_batch("CREATE TABLE hist._frontmatter_sorted (x INT);")
            .expect("blocker table");
        store
            .try_cluster_frontmatter_best_effort()
            .expect("non-invalidating blocker table rolls back without retiring");
        let fm_rows: i64 = store
            .connection()
            .query_row("SELECT count(*) FROM main.frontmatter", [], |r| r.get(0))
            .expect("frontmatter intact after rollback");
        assert_eq!(fm_rows, 2400);
    }

    // Downgrade pin to v17 and drop hist.base so migrate_v17_to_v18 hits a
    // schema error; open() must fall back cleanly to Self::recreate.
    {
        let raw = duckdb::Connection::open(&file).expect("raw open");
        raw.execute_batch(
            "UPDATE hist.pin SET cache_schema_version = 17; \
             DROP VIEW IF EXISTS main.base; \
             DROP VIEW IF EXISTS hist.base_latest; \
             DROP TABLE hist.base;",
        )
        .expect("break v17 schema");
    }
    let recreated = SqlStore::open(&file).expect("fallback recreate");
    assert!(
        recreated.pin().expect("pin").is_none(),
        "broken v17 migration must fall back to fresh v18 recreate"
    );
}
