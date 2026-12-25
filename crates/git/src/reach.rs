//! The reachable set, priced by what changed rather than by the history
//! (`docs/status.md` § How "a commit reaches it" is asked).
//!
//! The anchoring tips are every ref except git-annex's. What the published
//! branch (the base) reaches is cached per repository at
//! `<git common dir>/meridian/reach-v3.bin`; what only the other refs reach is
//! walked when a question needs it and never written, so a branch that comes or
//! goes leaves the cache whole. The cache moves forward with the base in pieces,
//! oldest commits first, written as they are done: a process stopped part-way
//! costs the next one only what was not written yet. One process moves it at a
//! time under an exclusive lock beside it; an unusable cache costs speed, never
//! the answer.
//!
//! Before a long move of the cache, the history of the asked pages alone is read
//! for a short while: most pins are blobs their own page once was. It cannot be
//! left to run: git took 119 s for one page of a sessions root, and a gate killed
//! in it would leave the next one nothing.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use crate::{GitFail, Repo, is_oid};

/// Refs that never anchor a pinned file: git-annex's location-log branches.
/// Passed as `--exclude` ahead of `--all`, so they apply to it alone.
pub(crate) const ANNEX_REFS: [&str; 5] = [
    "refs/heads/git-annex",
    "refs/heads/synced/git-annex",
    "refs/remotes/*/git-annex",
    "refs/remotes/*/synced/git-annex",
    "refs/annex/*",
];

/// The cache file, in `<git common dir>/meridian`.
/// Bumped to v3 so shallow caches written by pre-shallow-check v2 binaries are
/// never trusted after `git fetch --unshallow`.
const FILE: &str = "reach-v3.bin";

/// Exclusive builder lock beside [`FILE`].
const LOCK_FILE: &str = "reach-v3.lock";

/// The cache file's first line; a file that does not start with it is absent.
const MAGIC: &str = "meridian-reach v3";

/// Previous cache filename removed on shallow detection and whose orphan `.tmp`
/// writers are swept under [`LOCK_FILE`].
const LEGACY_V2_FILE: &str = "reach-v2.bin";

/// How the cache moves forward.
#[derive(Clone, Copy)]
struct Pieces {
    /// The commits in one piece. The cache stays where it is while the base is
    /// fewer than this ahead of it.
    commits: usize,
    /// The pieces walked beside each other.
    abreast: usize,
    /// The least time between two writes of an unfinished cache.
    write_every: Duration,
    /// How long the history of the asked pages alone may be read before a cache
    /// that has to move.
    page_history: Duration,
    /// Base wait for another process holding `reach-v3.lock` before degrading
    /// read-only when the lock holder makes no checkpoint progress (total stall
    /// bound is `2 * write_every + lock_wait`).
    lock_wait: Duration,
}

/// On a sessions root (200,000 commits, wide directories) 250 commits take git
/// about 5 s, anywhere in the history.
const PIECES: Pieces = Pieces {
    commits: 250,
    abreast: 4,
    write_every: Duration::from_secs(10),
    page_history: Duration::from_secs(5),
    lock_wait: Duration::from_secs(2),
};

/// One object id as raw bytes: SHA-1 left-aligned and zero-padded, so SHA-1 and
/// SHA-256 repositories share one fixed-size, sortable type.
pub(crate) type Oid = [u8; 32];

/// `hex` (either case) as an [`Oid`], or `None` when it is not a 40- or
/// 64-digit object id.
pub(crate) fn parse_oid(hex: &[u8]) -> Option<Oid> {
    if hex.len() != 40 && hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, [hi, lo]) in hex.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

fn nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// What the cache file holds: commits, and the sorted ids of what they reach.
#[derive(Default)]
struct Cached {
    tips: Vec<String>,
    oids: Vec<Oid>,
}

impl Cached {
    fn holds(&self, oid: Oid) -> bool {
        self.oids.binary_search(&oid).is_ok()
    }

    fn add(&mut self, oids: Vec<Oid>) {
        self.oids.extend(oids);
        self.oids.sort_unstable();
        self.oids.dedup();
    }
}

impl Repo {
    /// For each blob of `asks`, whether an anchoring ref reaches it. See the
    /// module docs.
    pub(crate) fn reached_through_cache(
        &self,
        asks: &[(&str, &Path)],
    ) -> Result<Vec<bool>, GitFail> {
        self.reached_in(PIECES, asks)
    }

    fn reached_in(&self, pieces: Pieces, asks: &[(&str, &Path)]) -> Result<Vec<bool>, GitFail> {
        let tips = self.anchoring_tips()?;
        let mut reached = vec![false; asks.len()];
        let mut open: Vec<(usize, Oid)> = asks
            .iter()
            .enumerate()
            .filter_map(|(i, (oid, _))| Some((i, parse_oid(oid.as_bytes())?)))
            .collect();
        if tips.is_empty() || open.is_empty() {
            return Ok(reached);
        }
        // Takes out of `open` what `held` answers with yes.
        let mut settle = |open: &mut Vec<(usize, Oid)>, held: &dyn Fn(Oid) -> bool| {
            open.retain(|(i, oid)| {
                reached[*i] = held(*oid);
                !reached[*i]
            });
            open.is_empty()
        };
        let initial_stamp = self.current_cache_stamp();
        let mut held = self.held(&tips);
        if settle(&mut open, &|oid| held.holds(oid)) {
            return Ok(reached);
        }
        if !self.is_shallow()
            && let Some(base) = self.base(&tips)?
            && !held.tips.contains(&base)
            && let ahead = self.commits(&base, &held.tips)?.len()
            && (held.tips.is_empty() || ahead >= pieces.commits)
        {
            // Not before a short move: one round of pieces takes no longer.
            if held.tips.is_empty() || ahead > pieces.commits.saturating_mul(pieces.abreast) {
                let pages: Vec<&Path> = open.iter().map(|(i, _)| asks[*i].1).collect();
                let seen = self.blobs_seen_at(&pages, pieces.page_history);
                if settle(&mut open, &|oid| seen.contains(&oid)) {
                    return Ok(reached);
                }
            }
            let wanted: Vec<Oid> = open.iter().map(|&(_, oid)| oid).collect();
            held = self.move_to(pieces, &wanted, initial_stamp)?;
            if settle(&mut open, &|oid| held.holds(oid)) {
                return Ok(reached);
            }
        }
        if !open.is_empty() && tips.iter().any(|tip| !held.tips.contains(tip)) {
            let mut wanted: HashSet<Oid> = open.iter().map(|&(_, oid)| oid).collect();
            self.walk(&tips, &held.tips, |oid| {
                if wanted.remove(&oid) {
                    settle(&mut open, &|q| q == oid);
                }
                !wanted.is_empty()
            })?;
        }
        Ok(reached)
    }

    /// Blobs the anchoring refs' commits had at one of `pages`, as many as one
    /// `git log --raw -- <pages>` names `within` that time. Each is reached; one
    /// that is absent may be reached all the same.
    fn blobs_seen_at(&self, pages: &[&Path], within: Duration) -> HashSet<Oid> {
        /// More pages than this and the log costs what a walk costs.
        const MAX_PAGES: usize = 64;
        let pages: BTreeSet<&Path> = pages.iter().copied().collect();
        if pages.len() > MAX_PAGES {
            return HashSet::new();
        }
        let mut cmd = self.command();
        cmd.env("GIT_LITERAL_PATHSPECS", "1").arg("log");
        for pattern in ANNEX_REFS {
            cmd.arg(format!("--exclude={pattern}"));
        }
        cmd.args(["--all", "--raw", "--no-abbrev", "-z", "--format=", "--"]);
        cmd.args(pages);
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            return HashSet::new();
        };
        let mut said = Vec::new();
        if let Some(mut stdout) = child.stdout.take() {
            let (ended, end) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut said = Vec::new();
                let _ = stdout.read_to_end(&mut said);
                let _ = ended.send(());
                said
            });
            if end.recv_timeout(within).is_err() {
                let _ = child.kill();
            }
            said = reader.join().unwrap_or_default();
        }
        let _ = child.wait();
        said.split(|b| *b == 0)
            .filter_map(raw_blobs)
            .flatten()
            .collect()
    }

    /// The branch the cache follows: the one the remote publishes, else the one
    /// checked out. `None` where neither names an anchoring ref's commit.
    fn base(&self, tips: &[String]) -> Result<Option<String>, GitFail> {
        for name in ["refs/remotes/origin/HEAD", "HEAD"] {
            let mut cmd = self.command();
            cmd.args(["for-each-ref", "--format=%(objectname)"]);
            let Some(branch) = self.symbolic_ref(name)? else {
                continue;
            };
            cmd.arg(branch);
            let stdout = self.run(cmd, "for-each-ref")?;
            let commit = String::from_utf8_lossy(&stdout).trim().to_ascii_lowercase();
            if tips.contains(&commit) {
                return Ok(Some(commit));
            }
        }
        Ok(None)
    }

    /// The full name `name` points at, or `None` when it is absent or no
    /// symbolic ref.
    fn symbolic_ref(&self, name: &str) -> Result<Option<String>, GitFail> {
        let out = self
            .command()
            .args(["symbolic-ref", "--quiet", name])
            .output()
            .map_err(|source| GitFail::Spawn {
                program: self.program.clone(),
                source,
            })?;
        let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok((out.status.success() && !target.is_empty()).then_some(target))
    }

    /// Whether `tips` still reach every tip recorded in `cached`.
    fn is_valid_for(&self, tips: &[String], cached: &Cached) -> bool {
        cached.tips.iter().all(|tip| tips.contains(tip)) || self.covers(tips, &cached.tips)
    }

    /// The cache, where `tips` still reach all of it; else an empty one.
    fn held(&self, tips: &[String]) -> Cached {
        self.cache_dir()
            .and_then(|dir| read_cache(&dir.join(FILE)).ok().flatten())
            .filter(|c| self.is_valid_for(tips, c))
            .unwrap_or_default()
    }

    /// Read-only metadata stamp of the current cache file, without creating
    /// directories or touching locks.
    fn current_cache_stamp(&self) -> Option<CacheStamp> {
        let common = self.common_dir().ok()?;
        cache_stamp(&common.join("meridian"))
    }

    /// Bring the cache to the current base, piece by piece, and return it.
    ///
    /// When another builder holds `reach-v3.lock`, follow its periodic
    /// checkpoints instead of immediately falling through to a duplicate
    /// full-history walk: return early as soon as a checkpoint settles every
    /// OID in `wanted` or reaches `base`, take over if the builder exits, and
    /// degrade read-only only if the cache shows no progress for
    /// `2 * write_every + lock_wait` (or the lock directory is unwritable).
    fn move_to(
        &self,
        pieces: Pieces,
        wanted: &[Oid],
        initial_stamp: Option<CacheStamp>,
    ) -> Result<Cached, GitFail> {
        let Some(dir) = self.cache_dir() else {
            let fresh_tips = self.anchoring_tips()?;
            return Ok(self.held(&fresh_tips));
        };
        let lock = match self.acquire_or_follow(&dir, pieces, wanted, initial_stamp)? {
            WaitOutcome::Locked(lock) => lock,
            WaitOutcome::Settled(cached) => return Ok(cached),
        };
        sweep_stale_tmps(&dir);
        let fresh_tips = self.anchoring_tips()?;
        let Some(base) = self.base(&fresh_tips)? else {
            return Ok(self.held(&fresh_tips));
        };
        let mut held = self.held(&fresh_tips);
        if held.tips.iter().any(|tip| tip == &base) {
            return Ok(held);
        }
        let mut commits = self.commits(&base, &held.tips)?;
        // Never drop or overwrite a cache whose tips already reach the base in
        // hand (e.g. a peer moved the cache ahead while this caller waited).
        if !held.tips.is_empty() && commits.is_empty() {
            return Ok(held);
        }
        // The cache is what the base reaches. One that followed another branch, or
        // this one before it was rewritten, holds more than that.
        if !held.tips.is_empty() && !self.covers(std::slice::from_ref(&base), &held.tips) {
            held = Cached::default();
            commits = self.commits(&base, &[])?;
        }
        // A failed write leaves the old file or none; the answer stands.
        let write = |held: &Cached| {
            let _ = write_cache(&dir, held);
        };
        let mut stops: Vec<String> = commits
            .into_iter()
            .skip(pieces.commits - 1)
            .step_by(pieces.commits)
            .collect();
        stops.push(base.clone());
        stops.dedup();
        let mut chunks = stops.chunks(pieces.abreast).peekable();
        let mut written = Instant::now();
        let mut checkpointed = false;
        while let Some(abreast) = chunks.next() {
            // `held` is what its tips reach after every round, so any process
            // can go on from it.
            let done = &held.tips;
            let walks: Vec<Result<Vec<Oid>, GitFail>> = std::thread::scope(|scope| {
                let running: Vec<_> = (0..abreast.len())
                    .map(|i| {
                        scope.spawn(move || {
                            let before = [done.as_slice(), &abreast[..i]].concat();
                            self.walk_all(&abreast[i..=i], &before)
                        })
                    })
                    .collect();
                running
                    .into_iter()
                    .map(|walk| {
                        walk.join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
            let mut found = Vec::new();
            for walk in walks {
                found.extend(walk?);
            }
            held.add(found);
            held.tips.extend_from_slice(abreast);
            if chunks.peek().is_some() && (!checkpointed || written.elapsed() >= pieces.write_every)
            {
                write(&held);
                written = Instant::now();
                checkpointed = true;
            }
        }
        // The base reaches every earlier stop.
        held.tips = vec![base];
        write(&held);
        drop(lock);
        Ok(held)
    }

    /// Whether `tip` has at least one commit not reached by `done` (`rev-list -n 1`).
    fn has_commits_ahead(&self, tip: &str, done: &[String]) -> Result<bool, GitFail> {
        const WHAT: &str = "rev-list -n 1";
        let mut cmd = self.command();
        cmd.args(["rev-list", "-n", "1", "--stdin"]);
        let revs = revs(&[tip.to_owned()], done);
        let stdout = self.run_with_stdin(cmd, WHAT, revs.into_bytes())?;
        Ok(!stdout.iter().all(u8::is_ascii_whitespace))
    }

    /// The commits `tip` reaches and `done` does not, each after its parents.
    fn commits(&self, tip: &str, done: &[String]) -> Result<Vec<String>, GitFail> {
        const WHAT: &str = "rev-list --reverse";
        let mut cmd = self.command();
        cmd.args(["rev-list", "--topo-order", "--reverse", "--stdin"]);
        let revs = revs(&[tip.to_owned()], done);
        let stdout = self.run_with_stdin(cmd, WHAT, revs.into_bytes())?;
        String::from_utf8_lossy(&stdout)
            .lines()
            .map(|line| {
                if is_oid(line) {
                    Ok(line.to_ascii_lowercase())
                } else {
                    Err(GitFail::Unexpected {
                        what: WHAT.to_owned(),
                        detail: format!("line is not an object id: {line:?}"),
                    })
                }
            })
            .collect()
    }

    /// The anchoring tips: `git rev-parse --all` minus [`ANNEX_REFS`], plus the
    /// `HEAD` commit of each worktree, sorted and deduplicated, lowercase hex.
    fn anchoring_tips(&self) -> Result<Vec<String>, GitFail> {
        let mut cmd = self.command();
        cmd.arg("rev-parse");
        for pattern in ANNEX_REFS {
            cmd.arg(format!("--exclude={pattern}"));
        }
        cmd.arg("--all");
        let stdout = self.run(cmd, "rev-parse --all")?;
        let mut tips = Vec::new();
        for line in String::from_utf8_lossy(&stdout).lines() {
            let tip = line.trim();
            if !is_oid(tip) {
                return Err(GitFail::Unexpected {
                    what: "rev-parse --all".to_owned(),
                    detail: format!("line is not an object id: {tip:?}"),
                });
            }
            tips.push(tip.to_ascii_lowercase());
        }
        tips.extend(self.worktree_heads()?);
        tips.sort();
        tips.dedup();
        Ok(tips)
    }

    /// The `HEAD` commit of every worktree (detached `HEAD`s included), skipping
    /// unborn all-zero heads.
    fn worktree_heads(&self) -> Result<Vec<String>, GitFail> {
        let mut cmd = self.command();
        cmd.args(["worktree", "list", "--porcelain", "-z"]);
        let stdout = self.run(cmd, "worktree list")?;
        let mut heads = Vec::new();
        for record in stdout.split(|b| *b == 0) {
            let Some(rest) = record.strip_prefix(b"HEAD ") else {
                continue;
            };
            let head = String::from_utf8_lossy(rest);
            let head = head.trim();
            if is_oid(head) && !head.bytes().all(|b| b == b'0') {
                heads.push(head.to_ascii_lowercase());
            }
        }
        Ok(heads)
    }

    /// Acquire `reach-v3.lock` or follow an active builder's checkpoints on
    /// `reach-v3.bin` until the lock is free, the checkpoint settles `wanted`
    /// or reaches `base`, or the holder shows no progress for
    /// `2 * write_every + lock_wait`.
    fn acquire_or_follow(
        &self,
        dir: &Path,
        pieces: Pieces,
        wanted: &[Oid],
        initial_stamp: Option<CacheStamp>,
    ) -> Result<WaitOutcome, GitFail> {
        let stale_wait = pieces
            .write_every
            .saturating_mul(2)
            .saturating_add(pieces.lock_wait);
        let mut last_stamp = initial_stamp;
        let mut last_progress = Instant::now();
        loop {
            match try_acquire_lock(dir) {
                LockState::Acquired(lock) => return Ok(WaitOutcome::Locked(lock)),
                LockState::Unwritable => {
                    let fresh_tips = self.anchoring_tips()?;
                    return Ok(WaitOutcome::Settled(self.held(&fresh_tips)));
                }
                LockState::Contended => {}
            }
            let stamp = cache_stamp(dir);
            if stamp.is_some() && stamp != last_stamp {
                last_stamp = stamp;
                if let Some(cached) = read_cache(&dir.join(FILE)).ok().flatten() {
                    let settles_wanted =
                        !wanted.is_empty() && wanted.iter().all(|oid| cached.holds(*oid));
                    if settles_wanted {
                        let fresh_tips = self.anchoring_tips()?;
                        if self.is_valid_for(&fresh_tips, &cached) {
                            return Ok(WaitOutcome::Settled(cached));
                        }
                    } else if cached.tips.len() == 1 {
                        let fresh_tips = self.anchoring_tips()?;
                        if let Some(base) = self.base(&fresh_tips)?
                            && (cached.tips.contains(&base)
                                || !self.has_commits_ahead(&base, &cached.tips).unwrap_or(true))
                            && self.is_valid_for(&fresh_tips, &cached)
                        {
                            return Ok(WaitOutcome::Settled(cached));
                        }
                    }
                }
                last_progress = Instant::now();
            }
            let Some(left) = stale_wait.checked_sub(last_progress.elapsed()) else {
                let fresh_tips = self.anchoring_tips()?;
                return Ok(WaitOutcome::Settled(self.held(&fresh_tips)));
            };
            if left.is_zero() {
                let fresh_tips = self.anchoring_tips()?;
                return Ok(WaitOutcome::Settled(self.held(&fresh_tips)));
            }
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }

    /// Whether this repository carries a non-empty shallow boundary file.
    /// When shallow, best-effort removes any pre-existing cache files so a
    /// later `--unshallow` cannot read a truncated cache.
    fn is_shallow(&self) -> bool {
        let Ok(common) = self.common_dir() else {
            return false;
        };
        let shallow = fs::metadata(common.join("shallow")).is_ok_and(|m| m.len() > 0);
        if shallow {
            purge_shallow_cache(&common);
        }
        shallow
    }

    /// `<git common dir>/meridian`, created; `None` when the repository is
    /// shallow or the directory cannot be created.
    fn cache_dir(&self) -> Option<PathBuf> {
        let common = self.common_dir().ok()?;
        if fs::metadata(common.join("shallow")).is_ok_and(|m| m.len() > 0) {
            purge_shallow_cache(&common);
            return None;
        }
        let dir = common.join("meridian");
        fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// Whether every object `old` reaches is still reached from `new`: the
    /// walk `old ^new` lists nothing. Stops at the first object; any failure
    /// (a pruned old tip) answers no, and the caller rebuilds.
    fn covers(&self, new: &[String], old: &[String]) -> bool {
        matches!(self.walk(old, new, |_| false), Ok(true))
    }

    /// Every object `git rev-list --objects <include> ^<exclude>` lists.
    fn walk_all(&self, include: &[String], exclude: &[String]) -> Result<Vec<Oid>, GitFail> {
        let mut oids = Vec::new();
        self.walk(include, exclude, |oid| {
            oids.push(oid);
            true
        })?;
        Ok(oids)
    }

    /// Whether this is a partial clone whose filters leave out blobs and nothing
    /// else, so the walk still has every commit and tree it descends through.
    fn leaves_blobs_out(&self) -> bool {
        let mut cmd = self.command();
        cmd.args([
            "config",
            "--get-regexp",
            r"^remote\..*\.partialclonefilter$",
        ]);
        let Ok(stdout) = self.run(cmd, "config partialclonefilter") else {
            return false;
        };
        let text = String::from_utf8_lossy(&stdout);
        let mut filters = text.lines().filter_map(|l| l.split_once(' ')).peekable();
        filters.peek().is_some() && filters.all(|(_, filter)| filter.starts_with("blob:"))
    }

    /// Stream `git rev-list --objects --stdin` over `include` and `^exclude`
    /// into `on_oid`, never holding git's whole output. `on_oid` answering
    /// `false` stops the walk: the result is then `Ok(false)`, and `Ok(true)`
    /// means the walk listed nothing.
    fn walk(
        &self,
        include: &[String],
        exclude: &[String],
        mut on_oid: impl FnMut(Oid) -> bool,
    ) -> Result<bool, GitFail> {
        const WHAT: &str = "rev-list --objects";
        let mut cmd = self.command();
        // A repository carrying a reachability bitmap answers from it; one
        // without walks as it would unasked.
        cmd.args(["rev-list", "--use-bitmap-index", "--objects", "--stdin"]);
        if self.leaves_blobs_out() {
            // git looks for every blob it lists and fetches each absent one by
            // itself, a round trip apiece. The id is all this walk wants.
            cmd.arg("--missing=print");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| GitFail::Spawn {
                program: self.program.clone(),
                source,
            })?;
        let revs = revs(include, exclude);
        let mut pipe = child
            .stdin
            .take()
            .ok_or_else(|| unexpected(WHAT, "stdin"))?;
        let feeder = std::thread::spawn(move || pipe.write_all(revs.as_bytes()));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| unexpected(WHAT, "stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| unexpected(WHAT, "stderr"))?;
        let drain = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            text
        });

        let listed = match read_oids(stdout, &mut on_oid) {
            Ok(listed) => listed,
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GitFail::Io {
                    what: WHAT.to_owned(),
                    source,
                });
            }
        };
        let (empty, stopped, bad_line) = match listed {
            Listed::All { empty } => (empty, false, None),
            Listed::Stopped => (false, true, None),
            Listed::Bad(token) => (false, false, Some(token)),
        };
        if stopped || bad_line.is_some() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|source| GitFail::Io {
            what: WHAT.to_owned(),
            source,
        })?;
        let _ = feeder.join();
        let stderr = drain.join().unwrap_or_default();
        if let Some(token) = bad_line {
            return Err(GitFail::Unexpected {
                what: WHAT.to_owned(),
                detail: format!("line does not start with an object id: {token:?}"),
            });
        }
        if stopped {
            return Ok(false);
        }
        if !status.success() {
            return Err(GitFail::Refused {
                what: WHAT.to_owned(),
                status: status.code(),
                stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
            });
        }
        Ok(empty)
    }
}

/// The `--stdin` lines that ask git for `include` without what `exclude` reaches.
fn revs(include: &[String], exclude: &[String]) -> String {
    let mut lines = String::new();
    for tip in include {
        lines.push_str(tip);
        lines.push('\n');
    }
    for tip in exclude {
        lines.push('^');
        lines.push_str(tip);
        lines.push('\n');
    }
    lines
}

/// The blobs one `--raw -z` record names, before and after:
/// `:<mode> <mode> <oid> <oid> <status>`. `None` for every other record.
fn raw_blobs(record: &[u8]) -> Option<impl Iterator<Item = Oid>> {
    let mut fields = record
        .trim_ascii_start()
        .strip_prefix(b":")?
        .split(|b| *b == b' ');
    let modes = [fields.next()?, fields.next()?];
    let oids = [fields.next()?, fields.next()?];
    let is_blob = |mode: &[u8]| mode.starts_with(b"100") || mode == b"120000";
    let blobs: Vec<Oid> = modes
        .into_iter()
        .zip(oids)
        .filter(|(mode, _)| is_blob(mode))
        .filter_map(|(_, oid)| parse_oid(oid))
        .collect();
    Some(blobs.into_iter())
}

/// How a [`read_oids`] pass ended.
enum Listed {
    /// git's output ran out; `empty` when it listed nothing.
    All { empty: bool },
    /// The consumer answered `false`.
    Stopped,
    /// A line that does not start with an object id, escaped.
    Bad(String),
}

/// Feed the leading object id of every `rev-list --objects` line to `on_oid`.
fn read_oids(stdout: impl Read, on_oid: &mut impl FnMut(Oid) -> bool) -> io::Result<Listed> {
    let mut empty = true;
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(Listed::All { empty });
        }
        let token = line
            .split(|b| *b == b' ' || *b == b'\n')
            .next()
            .unwrap_or_default();
        // `--missing=print` marks an object that is not here with a `?`.
        let token = token.strip_prefix(b"?").unwrap_or(token);
        if token.is_empty() {
            continue;
        }
        let Some(oid) = parse_oid(token) else {
            return Ok(Listed::Bad(token.escape_ascii().to_string()));
        };
        empty = false;
        if !on_oid(oid) {
            return Ok(Listed::Stopped);
        }
    }
}

fn unexpected(what: &str, pipe: &str) -> GitFail {
    GitFail::Unexpected {
        what: what.to_owned(),
        detail: format!("child {pipe} was not piped"),
    }
}

/// The cache at `path`: `Ok(None)` when absent or not in this format.
///
/// Layout: the [`MAGIC`] line, one `tip <hex>` line per tip, an
/// `objects <count>` line, then `count` raw 32-byte [`Oid`]s, sorted.
fn read_cache(path: &Path) -> io::Result<Option<Cached>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim_end() != MAGIC {
        return Ok(None);
    }
    let mut tips = Vec::new();
    let count = loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let text = line.trim_end();
        if let Some(tip) = text.strip_prefix("tip ") {
            tips.push(tip.to_owned());
        } else if let Some(n) = text.strip_prefix("objects ") {
            match n.parse::<usize>() {
                Ok(n) => break n,
                Err(_) => return Ok(None),
            }
        } else {
            return Ok(None);
        }
    };
    let mut oids: Vec<Oid> = vec![[0u8; 32]; count];
    for oid in &mut oids {
        reader.read_exact(oid)?;
    }
    if !oids.is_sorted() {
        return Ok(None);
    }
    Ok(Some(Cached { tips, oids }))
}

/// Result of a single non-blocking attempt to lock [`LOCK_FILE`].
enum LockState {
    Acquired(File),
    Contended,
    Unwritable,
}

/// Outcome of waiting for [`LOCK_FILE`] or following an active builder.
enum WaitOutcome {
    Locked(File),
    Settled(Cached),
}

/// Lightweight metadata fingerprint of [`FILE`] used to detect builder
/// checkpoints without reading the whole file on every poll tick.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn cache_stamp(dir: &Path) -> Option<CacheStamp> {
    let meta = fs::metadata(dir.join(FILE)).ok()?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    Some(CacheStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

/// Non-blocking attempt to acquire an exclusive lock on [`LOCK_FILE`].
fn try_acquire_lock(dir: &Path) -> LockState {
    let Ok(file) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
    else {
        return LockState::Unwritable;
    };
    match file.try_lock() {
        Ok(()) => LockState::Acquired(file),
        Err(TryLockError::WouldBlock) => LockState::Contended,
        Err(TryLockError::Error(_)) => LockState::Unwritable,
    }
}

/// Best-effort removal of any pre-existing `reach-v3.bin` / `reach-v2.bin`
/// when a shallow boundary is present, so a later `--unshallow` can never read
/// a truncated cache.
fn purge_shallow_cache(common: &Path) {
    let dir = common.join("meridian");
    let v3 = dir.join(FILE);
    let v2 = dir.join(LEGACY_V2_FILE);
    if !v3.exists() && !v2.exists() {
        return;
    }
    let _lock = match try_acquire_lock(&dir) {
        LockState::Acquired(f) => Some(f),
        LockState::Contended => return,
        LockState::Unwritable => None,
    };
    let _ = fs::remove_file(v3);
    let _ = fs::remove_file(v2);
}

/// Remove any `reach-v3.bin.*.tmp` (and legacy `reach-v2.bin.*.tmp`) files left
/// by killed writers; called only while holding the exclusive [`LOCK_FILE`].
fn sweep_stale_tmps(dir: &Path) {
    let v3_prefix = format!("{FILE}.");
    let v2_prefix = format!("{LEGACY_V2_FILE}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if (name.starts_with(&v3_prefix) || name.starts_with(&v2_prefix))
            && Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Write the cache through a temporary file and a rename, so a reader sees
/// the old file or the new one, never half of either.
fn write_cache(dir: &Path, cached: &Cached) -> io::Result<()> {
    let tmp = dir.join(format!("{FILE}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut out = io::BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        writeln!(out, "{MAGIC}")?;
        for tip in &cached.tips {
            writeln!(out, "tip {tip}")?;
        }
        writeln!(out, "objects {}", cached.oids.len())?;
        for oid in &cached.oids {
            out.write_all(oid)?;
        }
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        fs::rename(&tmp, dir.join(FILE))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    const EACH_COMMIT: Pieces = Pieces {
        commits: 1,
        abreast: 1,
        write_every: Duration::ZERO,
        page_history: Duration::from_secs(60),
        lock_wait: Duration::from_millis(200),
    };
    const NEVER_BEHIND: Pieces = Pieces {
        commits: usize::MAX,
        ..EACH_COMMIT
    };

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// `oids`, each asked at a page no commit has.
    fn nowhere<'a>(oids: &[&'a str]) -> Vec<(&'a str, &'static Path)> {
        oids.iter()
            .map(|oid| (*oid, Path::new("nowhere")))
            .collect()
    }

    fn commit(at: &Path, name: &str) {
        fs::write(at.join(name), name).expect("write");
        git(at, &["add", "-A"]);
        git(at, &["commit", "-q", "-m", name]);
    }

    /// `main` with five commits and a merge, and `alone`, one commit past it on
    /// a branch of its own. `main` is checked out.
    fn history() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = dir.path();
        git(at, &["init", "-q", "-b", "main"]);
        commit(at, "a");
        commit(at, "b");
        git(at, &["switch", "-q", "-c", "side"]);
        commit(at, "c");
        git(at, &["switch", "-q", "main"]);
        commit(at, "d");
        git(at, &["merge", "-q", "-m", "merge", "side"]);
        commit(at, "e");
        git(at, &["switch", "-q", "-c", "alone", "HEAD~2"]);
        commit(at, "f");
        git(at, &["switch", "-q", "main"]);
        dir
    }

    fn cache(dir: &tempfile::TempDir) -> Cached {
        read_cache(&dir.path().join(".git/meridian").join(FILE))
            .expect("read")
            .expect("a cache")
    }

    /// The blob of the file `name` that [`commit`] writes.
    fn blob(repo: &Repo, name: &str) -> String {
        let mut cmd = repo.command();
        cmd.args(["hash-object", "--stdin"]);
        let oid = repo.run_with_stdin(cmd, "hash-object", name.into());
        String::from_utf8_lossy(&oid.expect("blob"))
            .trim()
            .to_owned()
    }

    /// Walked in pieces, one or several beside each other, the cache holds what
    /// one walk of `main` lists, and nothing of the other branch.
    #[test]
    fn a_cache_moved_in_pieces_holds_what_the_base_reaches() {
        for abreast in [1, 3, 100] {
            let dir = history();
            let repo = Repo::at(dir.path());
            let (e, f) = (blob(&repo, "e"), blob(&repo, "f"));
            let pieces = Pieces {
                abreast,
                ..EACH_COMMIT
            };
            let absent = "0".repeat(40);
            let answer = repo.reached_in(pieces, &nowhere(&[&e, &f, &absent, "no id"]));
            assert_eq!(answer.expect("answer"), [true, true, false, false]);

            let main = repo.commits("main", &[]).expect("commits");
            let tip = main.last().expect("a tip").clone();
            let mut whole = Cached::default();
            whole.add(
                repo.walk_all(std::slice::from_ref(&tip), &[])
                    .expect("walk"),
            );
            let cache = cache(&dir);
            assert_eq!(cache.tips, [tip]);
            assert_eq!(cache.oids, whole.oids, "{abreast} abreast");
        }
    }

    /// A branch that goes takes its objects out of the answer and leaves the
    /// cache as it was: nothing the base reaches is walked again.
    #[cfg(unix)]
    #[test]
    fn a_branch_that_goes_leaves_the_cache() {
        let dir = history();
        let repo = Repo::at_with_program(dir.path(), COUNTING_GIT);
        let (a, f) = (blob(&repo, "a"), blob(&repo, "f"));
        let ask = || {
            repo.reached_in(EACH_COMMIT, &nowhere(&[&a, &f]))
                .expect("answer")
        };
        assert_eq!(ask(), [true, true]);
        let before = cache(&dir).oids;

        git(dir.path(), &["branch", "-q", "-D", "alone"]);
        fs::remove_file(dir.path().join("git-walks.log")).expect("rm log");
        assert_eq!(ask(), [true, false]);
        assert_eq!(cache(&dir).oids, before);
        let walks = fs::read_to_string(dir.path().join("git-walks.log")).expect("log");
        assert_eq!(walks.lines().count(), 1, "only the refs past the cache");
    }

    /// A blob its own page once was is answered from that page's history, and no
    /// cache is built for it; where git does not say in time, the cache is.
    #[cfg(unix)]
    #[test]
    fn the_history_of_the_page_comes_before_a_cache_that_has_to_move() {
        const HANGING_LOG: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/git-hanging-log.sh"
        );
        let dir = history();
        let repo = Repo::at(dir.path());
        let a = blob(&repo, "a");
        fs::write(dir.path().join("a"), "later").expect("write");
        git(dir.path(), &["commit", "-qam", "later"]);
        let asks = [(a.as_str(), Path::new("a"))];
        let file = dir.path().join(".git/meridian").join(FILE);

        let answer = repo.reached_in(EACH_COMMIT, &asks);
        assert_eq!(answer.expect("answer"), [true]);
        assert!(!file.exists(), "nothing was walked");

        let hanging = Repo::at_with_program(dir.path(), HANGING_LOG);
        let short = Pieces {
            page_history: Duration::from_millis(100),
            ..EACH_COMMIT
        };
        let answer = hanging.reached_in(short, &asks);
        assert_eq!(answer.expect("answer"), [true]);
        assert!(file.exists());
    }

    /// A cache that followed another branch keeps nothing of it: once that branch
    /// is gone, no commit reaches its blobs.
    #[test]
    fn a_cache_that_changes_branch_keeps_nothing_of_the_old_one() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let (a, f) = (blob(&repo, "a"), blob(&repo, "f"));
        let ask = || repo.reached_in(EACH_COMMIT, &nowhere(&[&a, &f, &"0".repeat(40)]));
        git(dir.path(), &["switch", "-q", "alone"]);
        assert_eq!(ask().expect("answer"), [true, true, false]);

        git(dir.path(), &["switch", "-q", "main"]);
        assert_eq!(ask().expect("answer"), [true, true, false]);
        git(dir.path(), &["branch", "-q", "-D", "alone"]);
        assert_eq!(ask().expect("answer"), [true, false, false]);
    }

    /// The cache stays put while the base is less than a piece ahead, and the
    /// new commits are in the answer all the same.
    #[test]
    fn commits_past_the_cache_are_in_the_answer() {
        let dir = history();
        let repo = Repo::at(dir.path());
        repo.reached_in(EACH_COMMIT, &nowhere(&[&"0".repeat(40)]))
            .expect("build");
        let before = cache(&dir).tips;
        commit(dir.path(), "g");
        let g = blob(&repo, "g");
        assert_eq!(
            repo.reached_in(NEVER_BEHIND, &nowhere(&[&g]))
                .expect("answer"),
            [true]
        );
        assert_eq!(cache(&dir).tips, before);
        assert_eq!(
            repo.reached_in(EACH_COMMIT, &nowhere(&[&g]))
                .expect("answer"),
            [true]
        );
        assert_ne!(cache(&dir).tips, before);
    }

    #[cfg(unix)]
    const COUNTING_GIT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/git-stop.sh");

    /// A process stopped in the middle of the first build leaves the pieces it
    /// wrote, and the next one asks git for the rest alone.
    #[cfg(unix)]
    #[test]
    fn a_stopped_build_is_continued_not_started_over() {
        let dir = history();
        let log = dir.path().join("git-walks.log");
        let stop = dir.path().join("stop-walks");
        let repo = Repo::at_with_program(dir.path(), COUNTING_GIT);
        let e = blob(&repo, "e");

        fs::write(&stop, "").expect("stop");
        repo.reached_in(EACH_COMMIT, &nowhere(&[&e]))
            .expect_err("stopped");
        assert_eq!(cache(&dir).tips.len(), 3, "the three pieces it finished");

        fs::remove_file(&stop).expect("rm stop");
        fs::remove_file(&log).expect("rm log");
        assert_eq!(
            repo.reached_in(EACH_COMMIT, &nowhere(&[&e]))
                .expect("answer"),
            [true]
        );
        // `main` has six commits. Three walks see that the refs still reach the
        // three pieces, before the lock and after it, and that `main` does.
        let walks = fs::read_to_string(&log).expect("log").lines().count();
        assert_eq!(
            walks,
            3 + 3,
            "the three written pieces are not walked again"
        );
        assert_eq!(cache(&dir).tips.len(), 1);
    }

    /// A pin on an earlier commit of a detached worktree's HEAD stays anchored
    /// even when the cache is warm at main (so page history is skipped).
    #[test]
    fn a_detached_worktree_head_anchors_its_history() {
        let dir = history();
        let repo = Repo::at(dir.path());
        // Warm the cache at main so page history is skipped (0 commits behind).
        repo.reached_in(EACH_COMMIT, &nowhere(&[&"0".repeat(40)]))
            .expect("warm");

        let wt_parent = tempfile::tempdir().expect("wt parent");
        let wt = wt_parent.path().join("detached");
        let wt_str = wt.to_str().expect("utf8 path");
        git(
            dir.path(),
            &["worktree", "add", "-q", "--detach", wt_str, "main"],
        );

        // Two commits on the detached HEAD: `v1` is only in the earlier commit.
        fs::write(wt.join("doc.md"), "detached-v1").expect("write v1");
        git(&wt, &["add", "doc.md"]);
        git(&wt, &["commit", "-q", "-m", "v1"]);
        let v1 = blob(&repo, "detached-v1");
        fs::write(wt.join("doc.md"), "detached-v2").expect("write v2");
        git(&wt, &["add", "doc.md"]);
        git(&wt, &["commit", "-q", "-m", "v2"]);

        let asks = [(v1.as_str(), Path::new("doc.md"))];
        assert_eq!(
            repo.reached_in(PIECES, &asks).expect("main repo"),
            [true],
            "main repo must see earlier commit of detached linked worktree HEAD"
        );
        let wt_repo = Repo::at(&wt);
        assert_eq!(
            wt_repo.reached_in(PIECES, &asks).expect("detached wt"),
            [true],
            "detached worktree must see its own earlier HEAD commit"
        );
    }

    /// A process whose tips and base were read before a fetch and another
    /// writer's cache update must not drop or overwrite that newer cache.
    #[test]
    fn a_stale_mover_does_not_overwrite_a_newer_cache() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let cache_dir = dir.path().join(".git/meridian");
        fs::create_dir_all(&cache_dir).expect("mkdir");

        // Hold the lock so a concurrent caller reads the pre-fetch base/tips and
        // blocks waiting on `reach-v3.lock`.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache_dir.join(LOCK_FILE))
            .expect("open lock");
        lock.lock().expect("lock");

        let root = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let r = Repo::at(root);
            let pieces = Pieces {
                lock_wait: Duration::from_secs(30),
                ..EACH_COMMIT
            };
            let res = r.reached_in(pieces, &nowhere(&[&"0".repeat(40)]));
            let _ = tx.send(res);
        });

        // Give the waiter time to read pre-fetch tips/base and park on the lock.
        std::thread::sleep(Duration::from_millis(200));

        // Another commit arrives (e.g. via fetch) and another writer publishes the
        // complete cache at that newer commit while holding the lock.
        commit(dir.path(), "g");
        let g = blob(&repo, "g");
        let g_oid = parse_oid(g.as_bytes()).expect("oid");
        let new_tip = repo
            .commits("main", &[])
            .expect("commits")
            .last()
            .expect("tip")
            .clone();
        let mut newer = Cached {
            tips: vec![new_tip.clone()],
            oids: Vec::new(),
        };
        newer.add(
            repo.walk_all(std::slice::from_ref(&new_tip), &[])
                .expect("walk"),
        );
        assert!(newer.holds(g_oid));
        write_cache(&cache_dir, &newer).expect("write newer cache");

        // Release the lock: the stale waiter must re-read under the lock and keep
        // the newer cache intact.
        drop(lock);
        let answer = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("waiter finished")
            .expect("answer");
        let _ = waiter.join();
        assert_eq!(answer, [false]);
        let after = cache(&dir);
        assert_eq!(
            after.tips, newer.tips,
            "on-disk cache tips must not regress to the stale base"
        );
        assert!(after.holds(g_oid), "on-disk cache must still hold g");

        // Also check the case where the on-disk cache is strictly ahead of base
        // (e.g. cache tip is a descendant still reachable from another ref).
        git(dir.path(), &["branch", "-q", "ahead", "main"]);
        git(dir.path(), &["reset", "-q", "--hard", "HEAD~1"]);
        let got = repo
            .move_to(EACH_COMMIT, &[], None)
            .expect("move_to behind cache");
        assert!(
            got.holds(g_oid),
            "must keep cache that already reaches base"
        );
        assert_eq!(cache(&dir).tips, newer.tips);
    }

    /// Holding `reach-v3.lock` without making progress must not block another
    /// caller indefinitely.
    #[test]
    fn a_locked_cache_does_not_block_indefinitely() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let e = blob(&repo, "e");
        let cache_dir = dir.path().join(".git/meridian");
        fs::create_dir_all(&cache_dir).expect("mkdir");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache_dir.join(LOCK_FILE))
            .expect("open lock");
        lock.lock().expect("lock");
        assert!(
            matches!(try_acquire_lock(&cache_dir), LockState::Contended),
            "try_acquire_lock must report Contended when the lock stays held"
        );

        let root = dir.path().to_path_buf();
        let e_owned = e.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let r = Repo::at(root);
            let res = r.reached_in(EACH_COMMIT, &nowhere(&[e_owned.as_str()]));
            let _ = tx.send(res);
        });

        // Wait while `lock` is STILL held: a blocking `lock()` never returns
        // before `drop(lock)`, whereas bounded `try_lock` answers read-only.
        let received = rx.recv_timeout(Duration::from_secs(30));
        drop(lock);
        let _ = worker.join();
        let answer = received
            .expect("caller must not block past bounded lock wait")
            .expect("answer");
        assert_eq!(answer, [true]);
    }

    /// Orphan `reach-v3.bin.<pid>.tmp` and legacy `reach-v2.bin.<pid>.tmp`
    /// files from killed writers are swept once the exclusive lock is held;
    /// unrelated files stay.
    #[test]
    fn stale_tmp_files_are_removed_under_the_lock() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let e = blob(&repo, "e");
        let cache_dir = dir.path().join(".git/meridian");
        fs::create_dir_all(&cache_dir).expect("mkdir");
        let stale_tmp = cache_dir.join(format!("{FILE}.999999.tmp"));
        let legacy_tmp = cache_dir.join(format!("{LEGACY_V2_FILE}.888888.tmp"));
        let keep = cache_dir.join("keep-me");
        fs::write(&stale_tmp, b"partial").expect("write tmp");
        fs::write(&legacy_tmp, b"legacy-partial").expect("write legacy tmp");
        fs::write(&keep, b"stay").expect("write keep");

        assert_eq!(
            repo.reached_in(EACH_COMMIT, &nowhere(&[&e]))
                .expect("answer"),
            [true]
        );
        assert!(
            !stale_tmp.exists(),
            "stale v3 tmp file must be swept under lock"
        );
        assert!(
            !legacy_tmp.exists(),
            "stale legacy v2 tmp file must be swept under lock"
        );
        assert!(keep.exists(), "unrelated file must not be touched");
    }

    /// A cache built while shallow must not poison reachability after
    /// `git fetch --unshallow`.
    #[test]
    fn a_shallow_clone_is_not_poisoned_after_unshallow() {
        let origin = history();
        let origin_repo = Repo::at(origin.path());
        let a = blob(&origin_repo, "a");
        // Replace `a` in a new tip commit so `a`'s old blob only exists behind
        // the shallow boundary of a `--depth 1` clone.
        fs::write(origin.path().join("a"), "a-replaced").expect("overwrite a");
        git(origin.path(), &["commit", "-qam", "replace a"]);
        let e = blob(&origin_repo, "e");

        let clone_parent = tempfile::tempdir().expect("clone parent");
        let shallow = clone_parent.path().join("shallow");
        let origin_url = format!("file://{}", origin.path().display());
        git(
            clone_parent.path(),
            &["clone", "-q", "--depth", "1", &origin_url, "shallow"],
        );

        let shallow_repo = Repo::at(&shallow);
        fs::create_dir_all(shallow.join(".git/meridian")).expect("mkdir");
        assert_eq!(
            shallow_repo
                .reached_in(EACH_COMMIT, &nowhere(&[&e]))
                .expect("while shallow"),
            [true]
        );
        assert!(
            !shallow.join(".git/meridian").join(LOCK_FILE).exists(),
            "shallow purge must not create reach-v3.lock when no cache files exist"
        );

        git(&shallow, &["fetch", "-q", "--unshallow"]);
        assert_eq!(
            shallow_repo
                .reached_in(EACH_COMMIT, &nowhere(&[&a]))
                .expect("after unshallow"),
            [true],
            "ancestor blob fetched by --unshallow must be reported reachable"
        );
    }

    /// While an active builder holds the cache lock and flushes intermediate
    /// historical-stop checkpoints before the final one, a concurrent caller
    /// must follow those checkpoints without running `covers` (`rev-list
    /// --objects`) or launching a duplicate full-history walk.
    #[cfg(unix)]
    #[test]
    fn an_active_builder_prevents_duplicate_full_history_walks() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let e = blob(&repo, "e");
        let e_oid = parse_oid(e.as_bytes()).expect("e oid");
        let commits = repo.commits("main", &[]).expect("commits");
        assert!(commits.len() >= 4, "need intermediate stops before tip");
        let tip = commits.last().expect("tip").clone();

        // Intermediate multi-stop checkpoint (historical stops, does not hold e).
        let mut cp_multi = Cached {
            tips: vec![commits[0].clone(), commits[1].clone()],
            oids: Vec::new(),
        };
        cp_multi.add(repo.walk_all(&cp_multi.tips, &[]).expect("cp_multi walk"));
        assert!(!cp_multi.holds(e_oid));

        // Intermediate single-stop checkpoint (historical stop, does not hold e).
        let mut cp_single = Cached {
            tips: vec![commits[2].clone()],
            oids: Vec::new(),
        };
        cp_single.add(repo.walk_all(&cp_single.tips, &[]).expect("cp_single walk"));
        assert!(!cp_single.holds(e_oid));

        // Final checkpoint at tip (holds e).
        let mut built = Cached {
            tips: vec![tip.clone()],
            oids: Vec::new(),
        };
        built.add(
            repo.walk_all(std::slice::from_ref(&tip), &[])
                .expect("walk"),
        );
        assert!(built.holds(e_oid));

        let cache_dir = dir.path().join(".git/meridian");
        fs::create_dir_all(&cache_dir).expect("mkdir");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache_dir.join(LOCK_FILE))
            .expect("open lock");
        lock.lock().expect("lock");

        let root = dir.path().to_path_buf();
        let e_owned = e.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let r = Repo::at_with_program(root, COUNTING_GIT);
            let pieces = Pieces {
                commits: 1,
                abreast: 1,
                write_every: Duration::from_millis(500),
                page_history: Duration::ZERO,
                lock_wait: Duration::from_millis(100),
            };
            let res = r.reached_in(pieces, &nowhere(&[e_owned.as_str()]));
            let _ = tx.send(res);
        });

        // Flush multi-stop and single-stop historical checkpoints while holding
        // the lock, then the final checkpoint.
        std::thread::sleep(Duration::from_millis(150));
        write_cache(&cache_dir, &cp_multi).expect("cp_multi write");
        std::thread::sleep(Duration::from_millis(150));
        write_cache(&cache_dir, &cp_single).expect("cp_single write");
        std::thread::sleep(Duration::from_millis(150));
        write_cache(&cache_dir, &built).expect("final checkpoint write");
        std::thread::sleep(Duration::from_millis(150));
        drop(lock);

        let answer = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("waiter finished")
            .expect("answer");
        let _ = waiter.join();
        assert_eq!(answer, [true]);

        let walks = fs::read_to_string(dir.path().join("git-walks.log"))
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            walks, 0,
            "waiter must follow intermediate and final checkpoints without spawning any object walk"
        );
    }

    /// A checkpoint flushed while a caller is inside `blobs_seen_at` must be
    /// inspected immediately on lock contention rather than waiting for the
    /// next checkpoint or `stale_wait`.
    #[cfg(unix)]
    #[test]
    fn a_checkpoint_written_during_page_history_settles_immediately() {
        const HANGING_LOG: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/git-hanging-log.sh"
        );
        let dir = history();
        let repo = Repo::at(dir.path());
        let e = blob(&repo, "e");
        let tip = repo
            .commits("main", &[])
            .expect("commits")
            .last()
            .expect("tip")
            .clone();
        let mut built = Cached {
            tips: vec![tip.clone()],
            oids: Vec::new(),
        };
        built.add(
            repo.walk_all(std::slice::from_ref(&tip), &[])
                .expect("walk"),
        );

        let cache_dir = dir.path().join(".git/meridian");
        fs::create_dir_all(&cache_dir).expect("mkdir");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache_dir.join(LOCK_FILE))
            .expect("open lock");
        lock.lock().expect("lock");

        let root = dir.path().to_path_buf();
        let e_owned = e.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let r = Repo::at_with_program(root, HANGING_LOG);
            let pieces = Pieces {
                commits: 1,
                abreast: 1,
                write_every: Duration::from_secs(5),
                page_history: Duration::from_millis(200),
                lock_wait: Duration::from_secs(5),
            };
            let res = r.reached_in(pieces, &[(e_owned.as_str(), Path::new("e"))]);
            let _ = tx.send(res);
        });

        // Flush checkpoint while waiter is still blocked inside blobs_seen_at.
        std::thread::sleep(Duration::from_millis(80));
        write_cache(&cache_dir, &built).expect("checkpoint during page_history");

        // Must settle well before stale_wait (15s) even while lock stays held.
        let received = rx.recv_timeout(Duration::from_secs(3));
        drop(lock);
        let _ = waiter.join();
        let answer = received
            .expect("waiter must inspect checkpoint written during blobs_seen_at without waiting for stale_wait")
            .expect("answer");
        assert_eq!(answer, [true]);
    }

    /// A multi-round build flushes its first checkpoint after the first round
    /// even when `write_every` has not elapsed, so waiting callers observe
    /// progress well inside `stale_wait`.
    #[cfg(unix)]
    #[test]
    fn first_round_flushes_checkpoint_before_write_every() {
        let dir = history();
        let stop = dir.path().join("stop-walks");
        let repo = Repo::at_with_program(dir.path(), COUNTING_GIT);
        let e = blob(&repo, "e");

        fs::write(&stop, "").expect("stop");
        let pieces = Pieces {
            commits: 1,
            abreast: 1,
            write_every: Duration::from_secs(60),
            page_history: Duration::ZERO,
            lock_wait: Duration::from_millis(50),
        };
        repo.reached_in(pieces, &nowhere(&[&e]))
            .expect_err("stopped at walk 4");
        let flushed = read_cache(&dir.path().join(".git/meridian").join(FILE))
            .expect("read")
            .expect("first round must flush a checkpoint before write_every");
        assert!(
            !flushed.tips.is_empty(),
            "first checkpoint must record completed stop tips"
        );
    }

    /// A truncated `reach-v2.bin` written while shallow by a pre-PR-602 engine
    /// must not poison ancestor reachability after `git fetch --unshallow`,
    /// whether `--unshallow` runs before or after the upgraded engine runs.
    #[test]
    fn a_preexisting_shallow_cache_does_not_poison_after_unshallow() {
        let origin = history();
        let origin_repo = Repo::at(origin.path());
        let a = blob(&origin_repo, "a");
        fs::write(origin.path().join("a"), "a-replaced").expect("overwrite a");
        git(origin.path(), &["commit", "-qam", "replace a"]);
        let e = blob(&origin_repo, "e");
        let tip = origin_repo
            .commits("main", &[])
            .expect("commits")
            .last()
            .expect("tip")
            .clone();

        let clone_parent = tempfile::tempdir().expect("clone parent");
        let origin_url = format!("file://{}", origin.path().display());

        // Helper: clone --depth 1 and plant a pre-PR-602 truncated reach-v2.bin
        // containing only depth-1 objects (missing ancestor blob `a`).
        let make_poisoned = |name: &str| {
            let p = clone_parent.path().join(name);
            git(
                clone_parent.path(),
                &["clone", "-q", "--depth", "1", &origin_url, name],
            );
            let r = Repo::at(&p);
            let mut truncated = Cached {
                tips: vec![tip.clone()],
                oids: Vec::new(),
            };
            truncated.add(
                r.walk_all(std::slice::from_ref(&tip), &[])
                    .expect("shallow walk"),
            );
            assert!(
                !truncated.holds(parse_oid(a.as_bytes()).expect("a oid")),
                "precondition: shallow walk must omit ancestor blob a"
            );
            let mdir = p.join(".git/meridian");
            fs::create_dir_all(&mdir).expect("mkdir");
            // Write pre-PR-602 v2 format explicitly to simulate pre-upgrade cache.
            let mut out = Vec::new();
            out.extend_from_slice(b"meridian-reach v2\n");
            out.extend_from_slice(
                format!("tip {tip}\nobjects {}\n", truncated.oids.len()).as_bytes(),
            );
            for oid in &truncated.oids {
                out.extend_from_slice(oid);
            }
            fs::write(mdir.join("reach-v2.bin"), out).expect("write legacy v2");
            p
        };

        // Case 1: unshallowed BEFORE the upgraded engine ever runs.
        let unshallowed_first = make_poisoned("unshallowed-first");
        git(&unshallowed_first, &["fetch", "-q", "--unshallow"]);
        assert_eq!(
            Repo::at(&unshallowed_first)
                .reached_in(EACH_COMMIT, &nowhere(&[&a, &e]))
                .expect("after unshallow before upgrade"),
            [true, true],
            "pre-existing shallow reach-v2.bin must not poison ancestor blob a after --unshallow"
        );

        // Case 2: upgraded engine runs WHILE still shallow, then --deepen, then --unshallow.
        let shallow_then_unshallow = make_poisoned("shallow-then-unshallow");
        assert_eq!(
            Repo::at(&shallow_then_unshallow)
                .reached_in(EACH_COMMIT, &nowhere(&[&e]))
                .expect("while shallow"),
            [true]
        );
        assert!(
            !shallow_then_unshallow
                .join(".git/meridian/reach-v2.bin")
                .exists(),
            "stale shallow reach-v2.bin must be removed when a shallow repo is seen"
        );
        git(&shallow_then_unshallow, &["fetch", "-q", "--deepen=2"]);
        assert_eq!(
            Repo::at(&shallow_then_unshallow)
                .reached_in(EACH_COMMIT, &nowhere(&[&e]))
                .expect("after deepen"),
            [true]
        );
        git(&shallow_then_unshallow, &["fetch", "-q", "--unshallow"]);
        assert_eq!(
            Repo::at(&shallow_then_unshallow)
                .reached_in(EACH_COMMIT, &nowhere(&[&a, &e]))
                .expect("after unshallow"),
            [true, true],
            "ancestor blob a must be reachable after --unshallow"
        );
    }
}
