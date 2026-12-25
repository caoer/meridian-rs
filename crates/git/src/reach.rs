//! The reachable set, priced by what changed rather than by the history
//! (`docs/status.md` § How "a commit reaches it" is asked).
//!
//! The anchoring tips are every ref except git-annex's. The set they reach is
//! cached per repository at `<git common dir>/meridian/reach-v1.bin`: same tips
//! → read as is; every old tip still reached → extend with the objects the new
//! tips add; otherwise → rebuild. A long walk goes in pieces, oldest commits
//! first, and leaves the cache at the last piece written: a process stopped
//! part-way costs the next one only what was not written yet. One process
//! updates at a time under an exclusive lock beside the cache; an unusable
//! cache costs speed, never the answer.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::{GitFail, ReachableSet, Repo, is_oid};

/// Refs that never anchor a pinned file: git-annex's location-log branches.
/// Passed as `--exclude` ahead of `--all`, so they apply to it alone.
pub(crate) const ANNEX_REFS: [&str; 5] = [
    "refs/heads/git-annex",
    "refs/heads/synced/git-annex",
    "refs/remotes/*/git-annex",
    "refs/remotes/*/synced/git-annex",
    "refs/annex/*",
];

/// The cache file's first line; a file that does not start with it is absent.
const MAGIC: &str = "meridian-reach v1";

/// How a long walk is cut: the commits in one piece, and the least time between
/// two writes of the cache.
#[derive(Clone, Copy)]
struct Pieces {
    commits: usize,
    write_every: Duration,
}

const PIECES: Pieces = Pieces {
    commits: 5000,
    write_every: Duration::from_secs(10),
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

/// What the cache file holds: the tips it was built from, and what they reach.
struct Cached {
    tips: Vec<String>,
    oids: Vec<Oid>,
}

impl Repo {
    /// The reachable set from the anchoring tips, through the per-repository
    /// cache. See the module docs.
    pub(crate) fn reachable_cached(&self) -> Result<ReachableSet, GitFail> {
        self.reachable_in(PIECES)
    }

    fn reachable_in(&self, pieces: Pieces) -> Result<ReachableSet, GitFail> {
        let tips = self.anchoring_tips()?;
        if tips.is_empty() {
            return Ok(ReachableSet::default());
        }
        let Some(dir) = self.cache_dir() else {
            return Ok(ReachableSet::from_unsorted(self.walk_all(&tips, &[])?));
        };
        // The lock serializes builders: a waiter reads what the holder wrote
        // instead of walking the same history beside it. No lock, no wait.
        let _lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("reach-v1.lock"))
            .ok()
            .filter(|f| f.lock().is_ok());
        let path = dir.join("reach-v1.bin");
        let cached = read_cache(&path).ok().flatten();
        let (mut done, mut oids) = match cached {
            Some(c) if c.tips == tips => return Ok(ReachableSet { oids: c.oids }),
            Some(c) if self.covers(&tips, &c.tips) => (c.tips, c.oids),
            _ => (Vec::new(), Vec::new()),
        };
        // `oids` is what `done` reaches, so the cache is whole after any piece
        // and the next caller extends it. A failed write leaves the old file or
        // none; the answer stands either way.
        let mut written = Instant::now();
        for stop in self.stops(&tips, &done, pieces.commits)? {
            oids.extend(self.walk_all(std::slice::from_ref(&stop), &done)?);
            done.push(stop);
            if written.elapsed() >= pieces.write_every {
                oids = ReachableSet::from_unsorted(oids).oids;
                let _ = write_cache(&dir, &path, &done, &oids);
                written = Instant::now();
            }
        }
        oids.extend(self.walk_all(&tips, &done)?);
        let set = ReachableSet::from_unsorted(oids);
        let _ = write_cache(&dir, &path, &tips, &set.oids);
        Ok(set)
    }

    /// The commits a walk from `done` to `tips` is cut at, oldest first: one in
    /// every `commits` of those `done` does not reach. None for a short walk.
    fn stops(
        &self,
        tips: &[String],
        done: &[String],
        commits: usize,
    ) -> Result<Vec<String>, GitFail> {
        const WHAT: &str = "rev-list --reverse";
        let mut cmd = self.command();
        cmd.args(["rev-list", "--topo-order", "--reverse", "--stdin"]);
        let stdout = self.run_with_stdin(cmd, WHAT, revs(tips, done).into_bytes())?;
        String::from_utf8_lossy(&stdout)
            .lines()
            .skip(commits - 1)
            .step_by(commits)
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

    /// The anchoring tips: `git rev-parse --all` minus [`ANNEX_REFS`], sorted
    /// and deduplicated, lowercase hex.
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
        tips.sort();
        tips.dedup();
        Ok(tips)
    }

    /// `<git common dir>/meridian`, created; `None` when it cannot be.
    fn cache_dir(&self) -> Option<PathBuf> {
        let dir = self.common_dir().ok()?.join("meridian");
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

/// Write the cache through a temporary file and a rename, so a reader sees
/// the old file or the new one, never half of either.
fn write_cache(dir: &Path, path: &Path, tips: &[String], oids: &[Oid]) -> io::Result<()> {
    let tmp = dir.join(format!("reach-v1.bin.{}.tmp", std::process::id()));
    let result = (|| {
        let mut out = io::BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        writeln!(out, "{MAGIC}")?;
        for tip in tips {
            writeln!(out, "tip {tip}")?;
        }
        writeln!(out, "objects {}", oids.len())?;
        for oid in oids {
            out.write_all(oid)?;
        }
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        fs::rename(&tmp, path)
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
        write_every: Duration::ZERO,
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

    /// Seven commits: two merged branches, and a commit on a branch of its own.
    fn history() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = dir.path();
        git(at, &["init", "-q", "-b", "main"]);
        let commit = |name: &str| {
            fs::write(at.join(name), name).expect("write");
            git(at, &["add", "-A"]);
            git(at, &["commit", "-q", "-m", name]);
        };
        commit("a");
        commit("b");
        git(at, &["switch", "-q", "-c", "side"]);
        commit("c");
        git(at, &["switch", "-q", "main"]);
        commit("d");
        git(at, &["merge", "-q", "-m", "merge", "side"]);
        commit("e");
        git(at, &["switch", "-q", "-c", "alone", "HEAD~2"]);
        commit("f");
        dir
    }

    #[test]
    fn a_walk_in_pieces_reaches_what_one_walk_reaches() {
        let dir = history();
        let repo = Repo::at(dir.path());
        let tips = repo.anchoring_tips().expect("tips");
        let whole = ReachableSet::from_unsorted(repo.walk_all(&tips, &[]).expect("walk"));

        assert_eq!(repo.reachable_in(EACH_COMMIT).expect("set"), whole);
        let cache = read_cache(&dir.path().join(".git/meridian/reach-v1.bin"))
            .expect("read")
            .expect("a cache");
        assert_eq!((cache.tips, cache.oids), (tips, whole.oids));
    }

    /// A process stopped in the middle of the first build leaves the pieces it
    /// wrote, and the next one asks git for the rest alone.
    #[cfg(unix)]
    #[test]
    fn a_stopped_build_is_continued_not_started_over() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = history();
        let tools = tempfile::tempdir().expect("tempdir");
        let log = tools.path().join("asked");
        // A git that fails from its fourth object walk on, while `stop` exists.
        let stop = tools.path().join("stop");
        let fake = tools.path().join("git");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--objects*) ;; *) exec git \"$@\";; esac\n\
                 echo walk >> '{log}'\n\
                 [ -e '{stop}' ] && [ $(wc -l < '{log}') -ge 4 ] && exit 1\n\
                 exec git \"$@\"\n",
                log = log.display(),
                stop = stop.display(),
            ),
        )
        .expect("fake git");
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::write(&stop, "").expect("stop");

        let repo = Repo::at_with_program(dir.path(), &fake);
        repo.reachable_in(EACH_COMMIT).expect_err("stopped");
        let path = dir.path().join(".git/meridian/reach-v1.bin");
        let left = read_cache(&path).expect("read").expect("a cache");
        assert_eq!(left.tips.len(), 3, "the three pieces it finished");

        fs::remove_file(&stop).expect("rm stop");
        fs::remove_file(&log).expect("rm log");
        let set = repo.reachable_in(EACH_COMMIT).expect("set");
        // One walk to see that the cache still holds, four commits, the tips.
        let walks = fs::read_to_string(&log).expect("log").lines().count();
        assert_eq!(walks, 6, "the three written pieces are not walked again");
        let tips = repo.anchoring_tips().expect("tips");
        assert_eq!(
            set,
            ReachableSet::from_unsorted(repo.walk_all(&tips, &[]).expect("walk"))
        );
    }
}
