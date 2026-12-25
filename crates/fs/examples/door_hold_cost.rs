//! What a write door's one memo hold costs on a large tree: pending events,
//! the target's live bytes, the guards, the rename and the overlay.
//!
//! `cargo run --release -p fs --example door_hold_cost -- <dir> [files] [writes]`
//! Builds `files` pages under `<dir>` (it must be empty), then times each step
//! of `writes` commits.

use std::path::{Path, PathBuf};
use std::time::Instant;

const STEPS: [&str; 7] = [
    "events: 16 members read and absorbed",
    "target: live bytes read and compared",
    "guards: root and folder token",
    "rename: verify, rename, fsync the directory",
    "overlay: leaf, chain root, journal mark",
    "WHOLE HOLD",
    "(outside) stage and fsync the temp",
];

fn rel(i: usize) -> PathBuf {
    PathBuf::from(format!("d{:03}/s{:02}/p{i}.md", i / 1000, i / 50 % 20))
}

fn read_digest(root: &Path, rel: &Path) -> [u8; 32] {
    model::leaf_digest(&std::fs::read(root.join(rel)).expect("read"))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("a directory"));
    let files: usize = args.next().map_or(391_000, |n| n.parse().expect("files"));
    let writes: usize = args.next().map_or(300, |n| n.parse().expect("writes"));
    let root = fs::WorkspaceRoot(dir.clone());
    for i in 0..files {
        let path = dir.join(rel(i));
        if i % 50 == 0 {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        }
        std::fs::write(path, format!("# Page {i}\n\n{}\n", "text ".repeat(200))).expect("seed");
    }
    let mut memo = fs::DomainCache::new();
    let started = Instant::now();
    memo.root(&root).expect("baseline");
    println!("{files} files, first observation {:?}", started.elapsed());

    let mut took: Vec<Vec<f64>> = vec![Vec::new(); STEPS.len()];
    for w in 0..writes {
        let target = rel((w * 7919 + 13) % files);
        let folder = target.parent().expect("parent").to_path_buf();
        memo.mark_overlay_moves();
        let before = std::fs::read(dir.join(&target)).expect("before");
        let mut after = before.clone();
        after.extend_from_slice(format!("write {w}\n").as_bytes());
        let candidate = model::candidate_of_body(
            &target.to_string_lossy(),
            String::from_utf8(after.clone()).expect("utf8"),
        );
        let staging = Instant::now();
        let staged = fs::stage_replace(&root, &target, &before, &candidate).expect("stage");
        took[6].push(staging.elapsed().as_secs_f64() * 1e6);
        let outside: Vec<PathBuf> = (0..16)
            .map(|k| rel((w * 104_729 + k * 31 + 1) % files))
            .filter(|p| *p != target)
            .collect();
        for path in &outside {
            std::fs::write(dir.join(path), format!("outside {w}\n")).expect("outside edit");
        }

        let hold = Instant::now();
        let mut step = Instant::now();
        let mut lap = |slot: usize| {
            took[slot].push(step.elapsed().as_secs_f64() * 1e6);
            step = Instant::now();
        };
        for path in &outside {
            memo.absorb_leaf(path, read_digest(&dir, path))
                .expect("absorb");
        }
        lap(0);
        let live = read_digest(&dir, &target);
        assert_eq!(memo.leaf_digest(&target), Some(live));
        lap(1);
        memo.overlay_root().expect("root");
        assert!(matches!(
            memo.scope_token(&folder),
            Ok(fs::ScopeToken::Token(_))
        ));
        lap(2);
        staged.commit().expect("commit");
        lap(3);
        memo.overlay_leaf(&target, model::leaf_digest(&after))
            .expect("overlay");
        memo.chain_root().expect("chain");
        memo.overlay_moves().expect("moves");
        memo.advance_overlay_mark();
        lap(4);
        took[5].push(hold.elapsed().as_secs_f64() * 1e6);
    }
    println!("{writes} writes, microseconds: p50 / p95 / max");
    for (name, mut us) in STEPS.iter().zip(took) {
        us.sort_by(f64::total_cmp);
        let at = |q: usize| us[(us.len() * q / 100).min(us.len() - 1)];
        println!(
            "{name:<46} {:>9.0} {:>9.0} {:>9.0}",
            at(50),
            at(95),
            at(100)
        );
    }
}
