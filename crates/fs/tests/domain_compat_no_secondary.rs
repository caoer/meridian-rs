//! Compatibility gate for U27 (`secondary:`) removal — Invariant (b):
//! a `meridian/domain.md` (or legacy `mdfs_config.yaml`) carrying a `secondary:`
//! key must be accepted with `secondary:` silently ignored (never refused),
//! while `ignore:` rules still take effect and stage-1 resolution uses standard
//! shortest-path / sibling / ambiguity rules without secondary yielding.

use std::path::Path;

use fs::domain::Scope;
use fs::{WorkspaceRoot, build_corpus, domain_snapshot};

#[test]
fn domain_md_with_secondary_key_is_ignored_not_refused() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("meridian")).unwrap();
    std::fs::create_dir_all(ws.join("z_live/a1/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(ws.join("past/a1/a1b2c3d4")).unwrap();
    std::fs::create_dir_all(ws.join("ignored")).unwrap();

    std::fs::write(
        ws.join("meridian/domain.md"),
        "---\nversion: 2\nignore:\n  - ignored/**\nsecondary:\n  - past/\n---\n# Domain\n",
    )
    .unwrap();
    std::fs::write(ws.join("z_live/a1/a1b2c3d4/a1b2c3d4.md"), "# Live\n").unwrap();
    std::fs::write(ws.join("past/a1/a1b2c3d4/a1b2c3d4.md"), "# Past\n").unwrap();
    std::fs::write(ws.join("past/a1/a1b2c3d4/note.md"), "See [[a1b2c3d4]].\n").unwrap();
    std::fs::write(ws.join("root.md"), "See [[a1b2c3d4]].\n").unwrap();
    std::fs::write(ws.join("ignored/skip.md"), "# Ignored\n").unwrap();

    let root = WorkspaceRoot(ws.to_path_buf());
    let scope = Scope::load(&root).expect("domain.md with secondary: must load, not refuse");
    assert!(
        !scope.domain.contains(Path::new("ignored/skip.md")),
        "ignore: beside secondary: must still exclude ignored/**"
    );
    assert!(
        scope
            .domain
            .contains(Path::new("past/a1/a1b2c3d4/a1b2c3d4.md")),
        "past/ remains in-domain"
    );

    let (files, _) = domain_snapshot(&root).expect("domain_snapshot");
    let (index, _docs, _unserved) = build_corpus(files);

    // Standard stage-1 resolution (no secondary yielding):
    // 1. Sibling inside `past/a1/a1b2c3d4/` hits its own sibling `past/a1/a1b2c3d4/a1b2c3d4.md`.
    assert_eq!(
        index.resolve_linkpath("a1b2c3d4", "past/a1/a1b2c3d4/note.md"),
        Some("past/a1/a1b2c3d4/a1b2c3d4.md".to_owned()),
        "secondary: in domain.md must be ignored (sibling resolves locally, not yielded to z_live/)"
    );
    // 2. Neutral caller at root sees both equal-depth candidates (`past/` < `z_live/`),
    // picking `past/` by standard tie-break rather than yielding `past/` to `z_live/`.
    let (picked, candidates) = index.resolve_linkpath_with_candidates("a1b2c3d4", "root.md");
    assert_eq!(
        picked,
        Some("past/a1/a1b2c3d4/a1b2c3d4.md".to_owned()),
        "secondary: in domain.md must be ignored (standard tie-break picks past/ before z_live/)"
    );
    assert_eq!(candidates.len(), 2);
}

#[test]
fn legacy_mdfs_config_yaml_with_secondary_key_is_ignored_not_refused() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let ws = dir.path();
    std::fs::write(
        ws.join("mdfs_config.yaml"),
        "ignore:\n  - ignored/**\nsecondary:\n  - past/\n",
    )
    .unwrap();

    let root = WorkspaceRoot(ws.to_path_buf());
    let scope = Scope::load(&root).expect("mdfs_config.yaml with secondary: must load, not refuse");
    assert!(!scope.domain.contains(Path::new("ignored/skip.md")));
    assert!(scope.domain.contains(Path::new("past/a.md")));
}
