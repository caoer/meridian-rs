//! Isolate §6.8 generation costs from memo, feed and heap census work.
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

fn measure<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let value = black_box(f());
    eprintln!("{label}: {:?}", start.elapsed());
    value
}

#[test]
#[ignore = "325k-member measurement, run in release mode with --nocapture"]
fn one_mover_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_owned());
    let text = "# A\n";
    let doc = Arc::new(model::build(text.into(), syntax::parse(text)));
    let digest = model::leaf_digest(text.as_bytes());
    let mut docs = model::Docs::new();
    let mut leaves = model::Leaves::new();
    let mut index = model::CorpusIndex::new();
    for i in 0..325_609 {
        let path = format!("agents/{i:08}/memos/member-{i:08}.md");
        index.insert(&path, &doc);
        leaves.insert(PathBuf::from(&path), digest);
        docs.insert(path, Arc::clone(&doc));
    }
    let index = Arc::new(index);
    let unserved = std::collections::BTreeMap::new();
    let rel = PathBuf::from("agents/00123456/memos/member-00123456.md");
    std::fs::create_dir_all(root.0.join(rel.parent().unwrap())).unwrap();
    let stamp = model::MerkleRoot("prepared snapshot".into());
    let prior = fs::CorpusPrior {
        docs: &docs,
        leaves: &leaves,
        unserved: &unserved,
        index: Some(&index),
    };
    for (label, body) in [
        ("content", "# B\n"),
        ("alias", "---\naliases: [moved]\n---\n# B\n"),
    ] {
        std::fs::write(root.0.join(&rel), body).unwrap();
        let moves = [(rel.clone(), Some(model::leaf_digest(body.as_bytes())))];
        let next = measure(label, || {
            fs::update_corpus(&root, &prior, &moves, Some(&stamp)).unwrap()
        });
        assert_eq!(next.parsed, 1);
        assert_eq!(next.indexed, usize::from(label == "alias"));
        assert_eq!(next.root, stamp);
        measure("release", || drop(next));
    }
    drop(measure("docs clone", || docs.clone()));
    drop(measure("leaves clone", || leaves.clone()));
    drop(measure("index clone", || (*index).clone()));

    // Keep census traversal outside the timing samples. Count the maps
    // and their strings, excluding parsed bodies and the index wrapper.
    let mut seen = model::allocation::Seen::default();
    let mut charge = |docs: &model::Docs, leaves: &model::Leaves, index: &model::CorpusIndex| {
        docs.heap_bytes(&mut seen, String::capacity, |_, _| 0)
            + leaves.heap_bytes(&mut seen, PathBuf::capacity, |_, _| 0)
            + index.shared_heap_bytes(&mut seen)
    };
    let base = charge(&docs, &leaves, &index);
    let digest = model::leaf_digest(&std::fs::read(root.0.join(&rel)).unwrap());
    let next = fs::update_corpus(&root, &prior, &[(rel, Some(digest))], Some(&stamp)).unwrap();
    let added = charge(&next.docs, &next.leaves, &next.index);
    eprintln!("map bytes: base {base}, additional alias generation {added}");
}
