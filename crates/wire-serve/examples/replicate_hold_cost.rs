//! Measure the real `replicate` write door (single-file and 64-file / 16 MiB
//! batch) on an existing large workspace tree (e.g., 391k files on a bare
//! metal), keeping every directory fsync inside the `.meridian/write.lock` +
//! memo hold.
//!
//! `cargo run --release -p wire-serve --example replicate_hold_cost -- <dir> [single_runs] [batch_runs]`
//!
//! Restores every touched file to its original bytes before exiting so a
//! shared 391k corpus stays untouched for other runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use wire::{NodeRev, Path};
use wire_serve::write::{
    MAX_REPLICATE_BATCH_BYTES, MAX_REPLICATE_BATCH_FILES, ReplicateArgs, ReplicateBatchArgs,
    ReplicateFileArgs, ResidentDoor, replicate, replicate_batch,
};

fn collect_md(root: &FsPath, dir: &FsPath, want: usize, out: &mut Vec<PathBuf>) {
    if out.len() >= want {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= want {
            return;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(name, ".git" | ".meridian" | "meridian") {
            continue;
        }
        if path.is_dir() {
            collect_md(root, &path, want, out);
        } else if path.extension().is_some_and(|e| e == "md")
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
}

fn parse_phase_us(rendered: &str, name: &str) -> u64 {
    let prefix = format!("{name}=");
    for tok in rendered.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let digits = rest.split('x').next().unwrap_or(rest);
            return digits.parse().unwrap_or(0);
        }
    }
    0
}

fn file_rev(body: &str) -> NodeRev {
    NodeRev(
        model::build(body.to_owned(), syntax::parse(body))
            .root
            .node_rev
            .0,
    )
}

fn sized_body(header: &str, target_len: usize) -> String {
    let mut s = format!("# {header}\n\n");
    let pad = format!("{}\n", "a".repeat(63));
    while s.len() + pad.len() <= target_len {
        s.push_str(&pad);
    }
    while s.len() + 1 < target_len {
        s.push('b');
    }
    if s.len() < target_len {
        s.push('\n');
    }
    assert_eq!(s.len(), target_len);
    s
}

fn fmt_ms(us: u64) -> String {
    format!("{}.{:02}", us / 1000, (us % 1000) / 10)
}

fn print_stats(label: &str, samples: &[u64]) {
    let mut v = samples.to_vec();
    v.sort_unstable();
    let at = |q: usize| v[(v.len() * q / 100).min(v.len() - 1)];
    println!(
        "{label:<36} n={:<4} p50={:>8} ms  p95={:>8} ms  max={:>8} ms",
        v.len(),
        fmt_ms(at(50)),
        fmt_ms(at(95)),
        fmt_ms(at(100))
    );
}

#[derive(Default)]
struct Samples {
    total: Vec<u64>,
    stage: Vec<u64>,
    hold: Vec<u64>,
    land: Vec<u64>,
    overlay: Vec<u64>,
}

impl Samples {
    fn record(&mut self, total_us: u64, rendered: &str) {
        self.total.push(total_us);
        self.stage.push(parse_phase_us(rendered, "replicate.stage"));
        self.hold.push(parse_phase_us(rendered, "replicate.hold"));
        self.land.push(parse_phase_us(rendered, "replicate.land"));
        self.overlay
            .push(parse_phase_us(rendered, "replicate.overlay"));
    }

    fn print(&self, header: &str, land_label: &str, overlay_label: &str) {
        println!("\n{header}");
        print_stats("door total (off-lock + hold)", &self.total);
        print_stats("  replicate.stage (off-lock)", &self.stage);
        print_stats("  replicate.hold (write.lock+memo)", &self.hold);
        print_stats(land_label, &self.land);
        print_stats(overlay_label, &self.overlay);
    }
}

fn run_single(
    root: &fs::WorkspaceRoot,
    cache: &Arc<Mutex<fs::DomainCache>>,
    target: &FsPath,
    runs: usize,
) -> Samples {
    let observe = || {
        let mut guard = cache.lock().expect("cache lock");
        guard.chain_root()
    };
    let rel = target.to_string_lossy().into_owned();
    let mut cur_rev = file_rev(&std::fs::read_to_string(root.0.join(target)).expect("read"));
    let mut samples = Samples::default();
    for r in 0..runs {
        let body = sized_body(&format!("Single run {r}"), 1024);
        let next_rev = file_rev(&body);
        let req = ReplicateArgs {
            path: Path(rel.clone()),
            body,
            rev: next_rev.clone(),
            if_file_rev: Some(cur_rev),
            if_absent: false,
            actor: Some("bench@replicate".to_string()),
            now: None,
        };
        let ledger = timing::op::begin();
        let started = Instant::now();
        let door = ResidentDoor {
            cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        replicate(root, None, &req, Some(door), None).expect("single replicate");
        let total_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        samples.record(total_us, &ledger.render());
        cur_rev = next_rev;
    }
    samples
}

fn run_batch(
    root: &fs::WorkspaceRoot,
    cache: &Arc<Mutex<fs::DomainCache>>,
    targets: &[PathBuf],
    runs: usize,
) -> Samples {
    let observe = || {
        let mut guard = cache.lock().expect("cache lock");
        guard.chain_root()
    };
    let per_file_bytes = MAX_REPLICATE_BATCH_BYTES / MAX_REPLICATE_BATCH_FILES;
    assert_eq!(
        per_file_bytes * MAX_REPLICATE_BATCH_FILES,
        MAX_REPLICATE_BATCH_BYTES
    );
    let mut cur_revs: Vec<NodeRev> = targets
        .iter()
        .map(|rel| file_rev(&std::fs::read_to_string(root.0.join(rel)).expect("read")))
        .collect();
    let mut samples = Samples::default();
    for r in 0..runs {
        let mut files = Vec::with_capacity(MAX_REPLICATE_BATCH_FILES);
        let mut next_revs = Vec::with_capacity(MAX_REPLICATE_BATCH_FILES);
        for (i, rel) in targets.iter().enumerate() {
            let body = sized_body(&format!("Batch run {r} member {i}"), per_file_bytes);
            let next_rev = file_rev(&body);
            files.push(ReplicateFileArgs {
                path: Path(rel.to_string_lossy().into_owned()),
                body,
                rev: next_rev.clone(),
                if_file_rev: Some(cur_revs[i].clone()),
                if_absent: false,
            });
            next_revs.push(next_rev);
        }
        let req = ReplicateBatchArgs {
            files,
            actor: Some("bench@replicate".to_string()),
            now: None,
        };
        let ledger = timing::op::begin();
        let started = Instant::now();
        let door = ResidentDoor {
            cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        replicate_batch(root, None, &req, Some(door), None).expect("batch replicate");
        let total_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        samples.record(total_us, &ledger.render());
        cur_revs = next_revs;
    }
    samples
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("workspace directory"));
    let single_runs: usize = args
        .next()
        .map_or(50, |s| s.parse().expect("single_runs usize"));
    let batch_runs: usize = args
        .next()
        .map_or(20, |s| s.parse().expect("batch_runs usize"));

    let loadavg = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_string();
    println!("workspace={} loadavg=\"{loadavg}\"", dir.display());

    let mut candidates = Vec::new();
    collect_md(&dir, &dir, 4096, &mut candidates);
    assert!(
        candidates.len() >= MAX_REPLICATE_BATCH_FILES,
        "need at least {MAX_REPLICATE_BATCH_FILES} markdown files, found {}",
        candidates.len()
    );
    let step = (candidates.len() / MAX_REPLICATE_BATCH_FILES).max(1);
    let targets: Vec<PathBuf> = (0..MAX_REPLICATE_BATCH_FILES)
        .map(|i| candidates[(i * step) % candidates.len()].clone())
        .collect();

    let mut originals: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for rel in &targets {
        let bytes = std::fs::read(dir.join(rel)).expect("read original");
        originals.insert(rel.clone(), bytes);
    }

    let root = fs::WorkspaceRoot(dir.clone());
    let cache = Arc::new(Mutex::new(fs::DomainCache::new()));
    let warm_start = Instant::now();
    {
        let mut guard = cache.lock().expect("cache lock");
        guard.root(&root).expect("initial baseline");
    }
    let distinct_parents = targets
        .iter()
        .filter_map(|p| p.parent())
        .collect::<BTreeSet<_>>()
        .len();
    println!(
        "baseline_warm_ms={:.1} targets={} distinct_parents={distinct_parents}",
        warm_start.elapsed().as_secs_f64() * 1000.0,
        targets.len(),
    );

    let single = run_single(&root, &cache, &targets[0], single_runs);
    single.print(
        "=== Row 1: replicate (1 file, 1 KiB) ===",
        "    replicate.land (rename+fsync)",
        "    replicate.overlay (1 leaf)",
    );

    let batch = run_batch(&root, &cache, &targets, batch_runs);
    batch.print(
        &format!(
            "=== Row 2: replicate.batch ({MAX_REPLICATE_BATCH_FILES} files, \
             {MAX_REPLICATE_BATCH_BYTES} bytes = 16 MiB) ==="
        ),
        "    replicate.land (64 renames+fsync)",
        "    replicate.overlay (64 leaves)",
    );

    for (rel, bytes) in originals {
        std::fs::write(dir.join(rel), bytes).expect("restore original");
    }
    let loadavg_end = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_string();
    println!("\nrestored=ok loadavg_end=\"{loadavg_end}\"");
}
