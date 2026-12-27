//! Git plumbing: the one organ that shells out to `git` for content-addressing.
//!
//! **Owns:** the operational blob-sha path (`git hash-object`, and the eager `-w`
//! write), the object-reachability probe (the `HEAD:<path>` batch
//! [`Repo::anchored_at_head`], and [`Repo::reached`] over the
//! cached history of each repository — `reach`), object presence/size lookups (one batched
//! `git cat-file --batch-check`), and the write history — the first-parent
//! `git log --name-status` walk ([`Repo::path_history`]) plus the batched blob
//! read ([`Repo::blobs_at`]). Every call runs against a [`Repo`] handle — a path
//! plus the git program — so a per-root world constructs one handle per root.
//!
//! **Never does:** compute an object id itself — git owns content-addressing;
//! this crate asks git and reports what git said. When git is absent, or the
//! root is not a repository, every call returns a typed [`GitFail`] — a
//! fabricated or guessed oid is a correctness breach, not a fallback. It also
//! never names a workspace, resolves a root, or holds a global.
//!
//! **Dependencies:** `std` only — the whole shell-out surface is one auditable
//! leaf.
//!
//! This is NOT the fingerprint hasher: `model::fingerprint` owns the engine's
//! content identity; this crate is the operational path that produces git's oid.
//! The two never merge.
//!
//! Filters are applied deliberately: [`Repo::blob_oid`] hashes through git's
//! default path-based rules, so the returned oid is the blob git would store.
//! `--no-filters` would mint an id that never appears in the object database.
//!
//! The three-state anchoring check: this crate gathers the facts;
//! `receipt::anchor::ObjectAnchor` classifies them. One check, one question:
//!
//! ```no_run
//! # use std::path::Path;
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let repo = git::Repo::at("/path/to/root");
//! let page = Path::new("notes/plan.md");
//! let oid = repo.blob_oid(page)?;
//! let reached = repo.reached(&[(&oid, page)])?; // ONCE per check, with every blob
//! let present = repo.object_exists(&oid)?;
//! // receipt::anchor::ObjectAnchor::classify(&ObjectAnchorFacts {
//! //     object_present: present,
//! //     reachable_from_commit: reached[0],
//! // })
//! # let _ = (present, reached);
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

mod reach;

/// When enabled (e.g. by `mrd check`), Linux `git` children install
/// `PR_SET_PDEATHSIG` in `pre_exec` so they die if their parent is `SIGKILL`ed
/// or OOM-killed. Off by default so long-lived multi-GiB processes (the
/// resident daemon) keep Rust `std`'s `posix_spawn` fast path and avoid
/// `fork()` page-table copies on every git call.
static CHILD_PDEATHSIG: AtomicBool = AtomicBool::new(false);

/// Opt into (or out of) Linux `PR_SET_PDEATHSIG` on child `git` processes
/// spawned by [`Repo`] in this process.
pub fn set_child_pdeathsig(enabled: bool) {
    CHILD_PDEATHSIG.store(enabled, Ordering::Relaxed);
}

/// Whether [`Repo`] currently installs `PR_SET_PDEATHSIG` on child `git`
/// processes.
#[must_use]
pub fn child_pdeathsig_enabled() -> bool {
    CHILD_PDEATHSIG.load(Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
mod linux_sys {
    use std::ffi::c_int;

    unsafe extern "C" {
        pub(super) fn getpid() -> c_int;
        pub(super) fn getppid() -> c_int;
        pub(super) fn prctl(option: c_int, ...) -> c_int;
        pub(super) fn _exit(status: c_int) -> !;
    }
}

/// The default git program — resolved through `PATH` like any other caller.
const GIT: &str = "git";

/// The stable fragment of git's not-a-repository fatal. Every invocation runs
/// with `LC_ALL=C` so this match is against git's C-locale wording, never a
/// translated one.
const NOT_A_REPO: &str = "not a git repository";

/// Set on the presence question ([`Repo::object_info`]): git answers from the
/// local object database alone. In a partial clone an absent object is
/// otherwise asked of the promisor remote first — a network call per check, and
/// minutes of CPU when the remote does not hold it — and "absent here" is the
/// fact that question reports.
const NO_LAZY_FETCH: &str = "GIT_NO_LAZY_FETCH";

/// Repository-location variables that override `-C <root>` or alter how git
/// computes `--show-prefix` and the worktree top-level. Always cleared so
/// `-C <root>` discovers [`Repo::root`]'s own worktree, git directory, and
/// prefix (a linked worktree hook exports `GIT_DIR` without `GIT_WORK_TREE`,
/// which both hijacks mounted roots and turns a nested root into a top-level
/// worktree with an empty prefix).
const GIT_LOCATION_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_SUPER_PREFIX",
];

/// Repository-local variables that belong to the committing repository alone
/// (`git rev-parse --local-env-vars` minus [`GIT_LOCATION_ENV_VARS`], plus
/// `GIT_NAMESPACE`). Dropped for any [`Repo`] whose discovered git directory is
/// not the caller's committing repository; preserved for the committing
/// repository itself so a partial commit's `GIT_INDEX_FILE` still governs it.
const GIT_FOREIGN_LOCAL_ENV_VARS: &[&str] = &[
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Global pathspec environment variables that git rejects as mutually
/// incompatible (`exit 128`) whenever a plumbing call passes
/// `GIT_LITERAL_PATHSPECS=1`, `--literal-pathspecs`, or `:(top,literal)`
/// pathspec magic. Cleared unconditionally in [`Repo::command`].
const GIT_PATHSPEC_ENV_VARS: &[&str] = &[
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// One path in an interval that is not the worktree's, as
/// [`Repo::staged_divergence`] reports it: the path, and the content a commit will
/// record for it — `Some(bytes)`, or `None` when the commit REMOVES the path.
///
/// The shape, not a wrapper, so `fs::overlay_snapshot` consumes it without this
/// std-only leaf appearing in that crate's dependency graph. One vocabulary across
/// the seam: `None` means REMOVED on both sides of it.
pub type StagedPath = (String, Option<Vec<u8>>);

/// A handle on ONE git repository: the root to run `git -C` in, plus the git
/// program to run.
///
/// **The repo is a handle, never a singleton (seam rule D12).** Nothing in this
/// crate discovers "the" repository or caches one globally; a caller holding
/// two roots constructs two handles and the code above is unchanged. A later
/// per-root git repo plugs in by constructing `Repo::at(root_for(root_name))`
/// at the call site.
///
/// Construction is infallible and does no I/O — a non-repo root is not an error
/// until a call is made, and then it is the typed [`GitFail::NotARepo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    root: PathBuf,
    program: OsString,
}

impl Repo {
    /// A handle on the repository rooted at `root`, run through the `git` on
    /// `PATH`.
    pub fn at(root: impl Into<PathBuf>) -> Repo {
        Repo {
            root: root.into(),
            program: OsString::from(GIT),
        }
    }

    /// A handle that runs `program` instead of the `git` on `PATH` — for a
    /// pinned git binary, and the seam the honest-degradation gate uses to
    /// prove an absent git returns [`GitFail::Spawn`] rather than a sha.
    pub fn at_with_program(root: impl Into<PathBuf>, program: impl Into<OsString>) -> Repo {
        Repo {
            root: root.into(),
            program: program.into(),
        }
    }

    /// The root this handle runs `git -C` in.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The object id of `path`'s content as git would store it — read-only, the
    /// object database is not touched.
    ///
    /// `path` may be absolute inside [`Repo::root`] or already repo-relative.
    /// Filters apply (see the crate docs): the returned oid is the blob a
    /// commit of these bytes would reference.
    ///
    /// # Errors
    /// [`GitFail::Spawn`] when git cannot be run, [`GitFail::NotARepo`] when the
    /// root is not a repository, [`GitFail::Refused`] when git rejects the path
    /// (missing file, outside the work tree).
    pub fn blob_oid(&self, path: &Path) -> Result<String, GitFail> {
        self.hash_object(path, false)
    }

    /// [`Repo::blob_oid`] for each of `paths`, in input order, without a git
    /// child per file.
    ///
    /// **The index answers for an unchanged file.** A path the index holds at
    /// stage 0, with neither the assume-unchanged nor the skip-worktree bit, and
    /// that `git diff-files` does not report, hashes to its index entry — the
    /// filtered blob git already computed. Two listings (`ls-files -s -v`,
    /// `diff-files`) answer that for every path.
    ///
    /// **The rest are hashed in ONE `git hash-object --stdin-paths`** — changed,
    /// flagged and untracked files, each through its own filters. That batch
    /// takes the paths that are files on disk and fit one line. Any other path,
    /// and every one of them when the batch itself fails (one unreadable file
    /// ends that child), is asked alone — so each entry is exactly what
    /// [`Repo::blob_oid`] answers for it, the refusal included.
    #[must_use]
    pub fn blob_oids(&self, paths: &[&Path]) -> Vec<Result<String, GitFail>> {
        let names: Vec<String> = paths
            .iter()
            .map(|path| self.relative(path).to_string_lossy().into_owned())
            .collect();
        let indexed = self.unchanged_index_oids(&names).unwrap_or_default();
        let batched: Vec<bool> = paths
            .iter()
            .zip(&names)
            .map(|(path, name)| {
                !indexed.contains_key(name.as_str())
                    && !name.contains('\n')
                    && !name.contains('\r')
                    && self.root.join(path).is_file()
            })
            .collect();
        let mut answers = self
            .hash_paths(paths, &batched)
            .unwrap_or_default()
            .into_iter();
        paths
            .iter()
            .zip(&names)
            .zip(&batched)
            .map(|((path, name), batched)| {
                let hashed = answers.next();
                match (indexed.get(name.as_str()), hashed) {
                    (Some(oid), _) => Ok(oid.clone()),
                    (None, Some(oid)) if *batched => Ok(oid),
                    _ => self.blob_oid(path),
                }
            })
            .collect()
    }

    /// The index oid of each of `names` (root-relative) whose worktree file is
    /// what the index records: a stage-0 entry tagged `H` by `ls-files -v` —
    /// so neither assume-unchanged nor skip-worktree, bits under which git
    /// stops looking at the file — that `diff-files` does not list. An
    /// intent-to-add entry is one `diff-files` lists. `None` when git could not
    /// be asked; the caller then hashes every file.
    fn unchanged_index_oids<'n>(&self, names: &'n [String]) -> Option<HashMap<&'n str, String>> {
        if names.is_empty() {
            return None;
        }
        self.require_repo().ok()?;
        let mut wanted: HashMap<&[u8], &'n str> =
            names.iter().map(|n| (n.as_bytes(), n.as_str())).collect();

        // Both listings are relative to the root and confined to it.
        // Narrow by pathspec for small batches so one-card checks never scan a
        // 100k-entry index.
        let narrow = names.len() <= 64;
        let mut cmd = self.command();
        cmd.args(["diff-files", "--relative", "--name-only", "-z"]);
        if narrow {
            cmd.env("GIT_LITERAL_PATHSPECS", "1");
            cmd.arg("--");
            cmd.args(names);
        }
        for changed in self.run(cmd, "diff-files").ok()?.split(|b| *b == 0) {
            wanted.remove(changed);
        }

        let mut cmd = self.command();
        cmd.args(["ls-files", "-s", "-v", "-z"]);
        if narrow {
            cmd.env("GIT_LITERAL_PATHSPECS", "1");
            cmd.arg("--");
            cmd.args(names);
        }
        let stdout = self.run(cmd, "ls-files -s -v").ok()?;
        let mut out = HashMap::new();
        // An entry is `<tag> <mode> <oid> <stage>\t<path>`, NUL-terminated.
        for entry in stdout.split(|b| *b == 0) {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let Some(name) = wanted.get(&entry[tab + 1..]) else {
                continue;
            };
            let fields: Vec<&[u8]> = entry[..tab].split(|b| *b == b' ').collect();
            if let [b"H", _, oid, b"0"] = fields[..]
                && let Ok(oid) = std::str::from_utf8(oid)
                && is_oid(oid)
            {
                out.insert(*name, oid.to_ascii_lowercase());
            }
        }
        Some(out)
    }

    /// One `hash-object --stdin-paths` over the paths marked in `take` (split
    /// into two only when some paths bypass a no-op `filter=annex` and others
    /// do not): their oids in order, or `None` when a child did not answer
    /// every one. The answer is padded so it lines up with `paths`: an unmarked
    /// path holds an empty placeholder the caller never reads.
    fn hash_paths(&self, paths: &[&Path], take: &[bool]) -> Option<Vec<String>> {
        let taken: Vec<(usize, &Path)> = paths
            .iter()
            .zip(take)
            .enumerate()
            .filter_map(|(i, (path, take))| take.then_some((i, self.relative(path))))
            .collect();
        if taken.is_empty() || self.require_repo().is_err() {
            return None;
        }
        let mut out = vec![String::new(); paths.len()];
        if !self.annex_config_allows_bypass().unwrap_or(false)
            || self.annex_branch_config_overrides()
        {
            let oids = self.hash_paths_batch(&taken, false)?;
            for ((idx, _), oid) in taken.into_iter().zip(oids) {
                out[idx] = oid;
            }
            return Some(out);
        }

        let rels: Vec<&Path> = taken.iter().map(|(_, rel)| *rel).collect();
        let noop_flags = self
            .annex_noop_flags(&rels)
            .unwrap_or_else(|| vec![false; rels.len()]);

        let candidates: Vec<&Path> = taken
            .iter()
            .zip(&noop_flags)
            .filter_map(|((_, rel), noop)| {
                (*noop && !file_is_annex_pointer(&self.root.join(rel))).then_some(*rel)
            })
            .collect();
        let safe_index = self.paths_safe_to_bypass_index(&candidates);

        let mut skipped = Vec::new();
        let mut normal = Vec::new();
        for ((idx, rel), noop) in taken.into_iter().zip(noop_flags) {
            if noop
                && !file_is_annex_pointer(&self.root.join(rel))
                && safe_index
                    .get(normalize_rel_bytes(rel))
                    .copied()
                    .unwrap_or(false)
            {
                skipped.push((idx, rel));
            } else {
                normal.push((idx, rel));
            }
        }

        if !skipped.is_empty() {
            let oids = self.hash_paths_batch(&skipped, true)?;
            for ((idx, _), oid) in skipped.into_iter().zip(oids) {
                out[idx] = oid;
            }
        }
        if !normal.is_empty() {
            let oids = self.hash_paths_batch(&normal, false)?;
            for ((idx, _), oid) in normal.into_iter().zip(oids) {
                out[idx] = oid;
            }
        }
        Some(out)
    }

    fn hash_paths_batch(&self, items: &[(usize, &Path)], skip_annex: bool) -> Option<Vec<String>> {
        const WHAT: &str = "hash-object --stdin-paths";
        let mut stdin = Vec::new();
        for (_, rel) in items {
            stdin.extend_from_slice(rel.to_string_lossy().as_bytes());
            stdin.push(b'\n');
        }
        let mut cmd = self.command();
        if skip_annex {
            disable_annex_filter(&mut cmd);
        }
        cmd.args(["hash-object", "--stdin-paths"]);
        let stdout = self.run_with_stdin(cmd, WHAT, stdin).ok()?;
        let text = std::str::from_utf8(&stdout).ok()?;
        let mut lines = text.lines();
        let mut out = Vec::with_capacity(items.len());
        for _ in items {
            let oid = lines.next().filter(|line| is_oid(line))?;
            out.push(oid.to_ascii_lowercase());
        }
        Some(out)
    }

    /// The object id of `path`'s content, **written into the object database**
    /// (`git hash-object -w`) — the vibe eager write: the blob exists before any
    /// commit references it, so a pin can be verified against it immediately.
    ///
    /// A blob written this way is unreachable from every ref until the file is
    /// committed, so git may prune it once it ages past `gc.pruneExpire`
    /// (default `2.weeks.ago`). Committing the file is the only durable anchor.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`].
    pub fn write_blob(&self, path: &Path) -> Result<String, GitFail> {
        self.hash_object(path, true)
    }

    /// The object id of `bytes` **as if they were the file at `path`**
    /// (`hash-object --path <path> --stdin`) — the oid of content that is not on
    /// disk yet. `write` additionally stores the blob (`-w`), with the same
    /// residual G1 as [`Repo::write_blob`].
    ///
    /// A caller that must record the oid of bytes it has decided to write, but
    /// has not written, needs this: hashing the file first would content-address
    /// the state being replaced. `--path` is what keeps the answer equal to
    /// [`Repo::blob_oid`] on those same bytes once they land — git applies that
    /// path's own `.gitattributes` filters, so a filtered page cannot get one oid
    /// from disk and another from memory. When `git check-attr` assigns both
    /// `filter=annex` and `annex.largefiles=nothing` to `path` and `bytes` are
    /// not a git-annex pointer, `filter.annex.*` is disabled on the child so
    /// git does not spawn `git-annex filter-process` for an identity pass.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`].
    pub fn blob_oid_of_bytes(
        &self,
        path: &Path,
        bytes: &[u8],
        write: bool,
    ) -> Result<String, GitFail> {
        // Same guard, same reason as `hash_object`: outside a repository git
        // answers with a number about nothing.
        let rel = self.relative(path);
        let skip_annex = self.should_skip_annex_single(rel, is_annex_pointer(bytes))?;

        let mut cmd = self.command();
        if skip_annex {
            disable_annex_filter(&mut cmd);
        }
        cmd.arg("hash-object");
        if write {
            cmd.arg("-w");
        }
        cmd.arg("--path").arg(rel).arg("--stdin");
        let what = if write {
            "hash-object -w --stdin"
        } else {
            "hash-object --stdin"
        };
        let stdout = self.run_with_stdin(cmd, what, bytes.to_vec())?;
        let text = std::str::from_utf8(&stdout).unwrap_or_default().trim();
        if !is_oid(text) {
            return Err(GitFail::Unexpected {
                what: what.to_owned(),
                detail: format!("output is not an object id: {text:?}"),
            });
        }
        Ok(text.to_ascii_lowercase())
    }

    /// For each `(oid, path)`, whether a commit reaches the blob `oid`, at that
    /// path or any other: any commit of the anchoring refs, which are every ref
    /// except git-annex's. Input order. The path only says where to look first.
    ///
    /// Call this **once per check**, with every blob in question. What the
    /// published branch reaches is cached per repository and moved forward by
    /// what changed since; the other refs are walked only for a blob it does
    /// not hold (`docs/status.md` § How "a commit reaches it" is asked). An
    /// empty repository reaches nothing, and a string that is not an object id
    /// is never reached; neither is a failure.
    ///
    /// # Errors
    /// [`GitFail::Spawn`], [`GitFail::NotARepo`], or [`GitFail::Refused`] per
    /// [`Repo::blob_oid`]; [`GitFail::Unexpected`] when git's output is not the
    /// documented `<oid> [path]` shape.
    pub fn reached(&self, asks: &[(&str, &Path)]) -> Result<Vec<bool>, GitFail> {
        self.reached_through_cache(asks)
    }

    /// For each `(oid, path)`, whether the file at `HEAD:<path>` is that blob —
    /// in input order, from ONE `git ls-tree -r HEAD`: the whole tree is listed
    /// once and read against the asked paths, which costs less than a tree
    /// descent per path once there are many. `path` is relative to
    /// [`Repo::root`]. A `true` is anchored (HEAD reaches it); a `false` settles
    /// nothing, and only those need [`Repo::reached`]. An unborn HEAD
    /// or an absent path answers `false`. Only tree objects are read, so a blob
    /// a partial clone's filter left out is still matched.
    ///
    /// # Errors
    /// As [`Repo::reached`].
    pub fn anchored_at_head(&self, asks: &[(&str, &Path)]) -> Result<Vec<bool>, GitFail> {
        const WHAT: &str = "ls-tree -r HEAD";
        if asks.is_empty() {
            return Ok(Vec::new());
        }
        self.require_repo()?;
        if !self.head_exists()? {
            return Ok(vec![false; asks.len()]);
        }
        let paths: Vec<String> = asks
            .iter()
            .map(|(_, path)| path.to_string_lossy().into_owned())
            .collect();
        let mut at_head: HashMap<&[u8], &[u8]> =
            paths.iter().map(|p| (p.as_bytes(), &b""[..])).collect();

        // From a nested root git lists the paths under it, relative to it.
        // For small batches pass the asked paths directly so a one-card check
        // does not enumerate every tree entry in a 100k-file repository.
        let mut cmd = self.command();
        cmd.args(["ls-tree", "-r", "-z", "HEAD"]);
        if asks.len() <= 64 {
            cmd.env("GIT_LITERAL_PATHSPECS", "1");
            let mut unique: Vec<&str> = paths.iter().map(String::as_str).collect();
            unique.sort_unstable();
            unique.dedup();
            cmd.arg("--");
            cmd.args(unique);
        }
        let stdout = self.run(cmd, WHAT)?;
        // An entry is `<mode> <type> <oid>\t<path>`, NUL-terminated.
        for entry in stdout.split(|b| *b == 0) {
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            if let Some(slot) = at_head.get_mut(&entry[tab + 1..]) {
                let mut fields = entry[..tab].split(|b| *b == b' ');
                if fields.nth(1) == Some(&b"blob"[..]) {
                    *slot = fields.next().unwrap_or_default();
                }
            }
        }
        Ok(asks
            .iter()
            .zip(&paths)
            .map(|((oid, _), path)| {
                is_oid(oid) && at_head[path.as_bytes()].eq_ignore_ascii_case(oid.as_bytes())
            })
            .collect())
    }

    /// Whether this repository configures a promisor remote or partial-clone
    /// extension, in which an object absent from the local ODB can still be
    /// reachable from a commit.
    #[must_use]
    pub fn is_partial_clone(&self) -> bool {
        let mut cmd = self.command();
        cmd.args([
            "config",
            "--get-regexp",
            r"^(remote\..*\.promisor|extensions\.partialclone)$",
        ]);
        cmd.output()
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
    }

    /// Type and size for each of `oids`, in input order — `None` where the
    /// object is absent from the database. ONE `git cat-file --batch-check`
    /// process answers the whole slice, so a gauge over N pinned blobs spawns
    /// git once, not N times.
    ///
    /// # Errors
    /// [`GitFail::BadOid`] (before anything is spawned) when an entry is not a
    /// hex object id — a ref name like `HEAD` would otherwise resolve and answer
    /// a question nobody asked. Otherwise as [`Repo::reached`].
    pub fn object_info(&self, oids: &[&str]) -> Result<Vec<Option<ObjectInfo>>, GitFail> {
        for oid in oids {
            if !is_oid(oid) {
                return Err(GitFail::BadOid {
                    oid: (*oid).to_owned(),
                });
            }
        }
        if oids.is_empty() {
            return Ok(Vec::new());
        }

        // An older git (2.39 measured) does not answer `missing` for an absent
        // object a promisor pack promises: with lazy fetching off it dies,
        // naming the oid. That oid is absent here — the fact asked for — so it
        // is set aside and the rest are asked again.
        let mut promised: Vec<String> = Vec::new();
        loop {
            let asked: Vec<&str> = oids
                .iter()
                .copied()
                .filter(|oid| !promised.iter().any(|p| p.eq_ignore_ascii_case(oid)))
                .collect();
            match self.batch_check(&asked) {
                Ok(mut answers) => {
                    answers.reverse();
                    return Ok(oids
                        .iter()
                        .map(|oid| {
                            if promised.iter().any(|p| p.eq_ignore_ascii_case(oid)) {
                                None
                            } else {
                                answers.pop().flatten()
                            }
                        })
                        .collect());
                }
                Err(fail) => {
                    let absent = match &fail {
                        GitFail::Refused { stderr, .. } => unfetched_promise(stderr)
                            .filter(|oid| asked.iter().any(|a| a.eq_ignore_ascii_case(oid)))
                            .map(str::to_owned),
                        _ => None,
                    };
                    match absent {
                        Some(oid) => promised.push(oid),
                        None => return Err(fail),
                    }
                }
            }
        }
    }

    /// One `cat-file --batch-check` over `oids`, lazy fetching off: an answer
    /// per oid, in order.
    fn batch_check(&self, oids: &[&str]) -> Result<Vec<Option<ObjectInfo>>, GitFail> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = String::new();
        for oid in oids {
            query.push_str(oid);
            query.push('\n');
        }

        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch-check"])
            .env(NO_LAZY_FETCH, "1");
        let stdout = self.run_with_stdin(cmd, "cat-file --batch-check", query.into_bytes())?;

        let text = std::str::from_utf8(&stdout).map_err(|_| GitFail::Unexpected {
            what: "cat-file --batch-check".to_owned(),
            detail: "output is not UTF-8".to_owned(),
        })?;
        let mut info = Vec::with_capacity(oids.len());
        for line in text.lines() {
            info.push(parse_batch_line(line)?);
        }
        if info.len() != oids.len() {
            return Err(GitFail::Unexpected {
                what: "cat-file --batch-check".to_owned(),
                detail: format!(
                    "asked about {} objects, got {} answers",
                    oids.len(),
                    info.len()
                ),
            });
        }
        Ok(info)
    }

    /// Whether `oid` is present in the object database — the fact that splits
    /// pending-anchor (present, unreachable) from never-anchored (absent).
    ///
    /// For more than one oid call [`Repo::object_info`] with the whole slice;
    /// this is the single-object convenience over it.
    ///
    /// # Errors
    /// As [`Repo::object_info`].
    pub fn object_exists(&self, oid: &str) -> Result<bool, GitFail> {
        Ok(self
            .object_info(&[oid])?
            .first()
            .is_some_and(Option::is_some))
    }

    // -----------------------------------------------------------------------
    // the write HISTORY — what git recorded, path by path
    // -----------------------------------------------------------------------

    /// **Every recorded write, oldest first** — one [`PathChange`] per (commit,
    /// path) pair on the first-parent walk.
    ///
    /// This is the engine's ONLY history: the engine keeps no memory of its
    /// own, so archaeology is a git question and this is where it is asked.
    ///
    /// `pathspec` narrows the walk the way `git log -- <path>…` does; an empty
    /// slice walks the whole tree.
    ///
    /// ONE process for the whole walk. `-z` is not optional: without it git
    /// quotes unusual paths and a quoted path matches nothing on disk.
    ///
    /// A rename or copy reports the DESTINATION path — the path whose bytes the
    /// commit recorded.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`]; a repository with no commits answers empty rather
    /// than failing — "nothing recorded" is a history, not a fault.
    pub fn path_history(&self, pathspec: &[&str]) -> Result<Vec<PathChange>, GitFail> {
        self.require_repo()?;
        if !self.head_exists()? {
            return Ok(Vec::new());
        }

        let mut cmd = self.command();
        cmd.args([
            "log",
            "--reverse",
            "--first-parent",
            "--name-status",
            "-z",
            "--format=%x01%H%x02%an%x02%aI",
        ]);
        if !pathspec.is_empty() {
            cmd.arg("--");
            cmd.args(pathspec);
        }
        let stdout = self.run(cmd, "log --name-status")?;
        let text = String::from_utf8_lossy(&stdout);

        let mut out = Vec::new();
        let mut head: Option<(String, String, String)> = None;
        // `--format` terminates with a newline that `-z` does not swallow, so a
        // status token arrives as "\nM" and a header as "\n\u{1}<sha>…" — trim
        // it or every status reads as "not A, not D".
        let mut fields = text
            .split('\0')
            .map(|f| f.trim_matches('\n'))
            .filter(|f| !f.is_empty());
        while let Some(field) = fields.next() {
            if let Some(rest) = field.strip_prefix('\u{1}') {
                let mut parts = rest.splitn(3, '\u{2}');
                let commit = parts.next().unwrap_or_default().to_owned();
                let author = parts.next().unwrap_or_default().to_owned();
                let now = parts.next().unwrap_or_default().to_owned();
                head = Some((commit, author, now));
                continue;
            }
            let Some((commit, author, now)) = head.clone() else {
                // A status token before any commit header cannot be attributed;
                // skip it rather than inventing the commit it belongs to.
                continue;
            };
            let status = ChangeStatus::of(field);
            // A rename or copy carries the source path first; the destination is
            // the path this commit recorded.
            let path = if field.starts_with('R') || field.starts_with('C') {
                fields.next();
                fields.next()
            } else {
                fields.next()
            };
            let Some(path) = path else { break };
            out.push(PathChange {
                commit,
                author,
                now,
                path: path.to_owned(),
                status,
            });
        }
        Ok(out)
    }

    /// **The bytes at each `<rev>:<path>` spec, in input order** — `None` where
    /// the spec resolves to nothing (the path is absent from that tree, the rev
    /// does not exist, or the object is not a blob).
    ///
    /// ONE `git cat-file --batch` answers the whole slice, the way
    /// [`Repo::object_info`] does for `--batch-check`: a history walk over N
    /// writes asks for 2N sides and spawns git once, not 2N times.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`]; [`GitFail::Unexpected`] when the stream ends
    /// mid-object or answers a different number of specs than were asked.
    pub fn blobs_at(&self, specs: &[&str]) -> Result<Vec<Option<Vec<u8>>>, GitFail> {
        Ok(self
            .blobs_with_oids_at(specs)?
            .into_iter()
            .map(|answer| answer.map(|blob| blob.bytes))
            .collect())
    }

    /// **The oid AND the bytes at each `<rev>:<path>` spec, in input order** —
    /// [`Repo::blobs_at`] without discarding the identity git already printed.
    ///
    /// `cat-file --batch` heads every answer with `<oid> <type> <size>`, so a
    /// caller needing both reads them from one pipe. Re-deriving the oid is
    /// also a different question: `hash-object --path` applies the clean
    /// filter, so a filtered repository would mint an id history does not hold.
    ///
    /// # Errors
    /// As [`Repo::blobs_at`].
    pub fn blobs_with_oids_at(&self, specs: &[&str]) -> Result<Vec<Option<BlobAt>>, GitFail> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = String::new();
        for spec in specs {
            query.push_str(spec);
            query.push('\n');
        }

        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch"]);
        let stdout = self.run_with_stdin(cmd, "cat-file --batch", query.into_bytes())?;
        let answers = parse_batch_stream(&stdout)?;
        if answers.len() != specs.len() {
            return Err(GitFail::Unexpected {
                what: "cat-file --batch".to_owned(),
                detail: format!(
                    "asked about {} specs, got {} answers",
                    specs.len(),
                    answers.len()
                ),
            });
        }
        Ok(answers)
    }

    // -----------------------------------------------------------------------
    // the INDEX — what a commit is about to record (F1)
    // -----------------------------------------------------------------------

    /// **What the INDEX carries, for exactly the paths where the worktree would
    /// answer about something else** — the bytes a commit is about to record.
    ///
    /// Each entry is a [`StagedPath`]: `Some(bytes)` — the index holds these
    /// bytes and a commit will record them; `None` — this commit REMOVES the
    /// path (`git rm --cached`). Paths where index and worktree agree are
    /// absent, so the answer is an OVERLAY; an empty answer means the two
    /// intervals coincide.
    ///
    /// Only git knows what the index holds — including WHICH index:
    /// `git commit <pathspec>` builds a temporary index and hands the hook
    /// `GIT_INDEX_FILE`, which every query here inherits. The bytes are the
    /// BLOB's, so a clean filter or eol conversion yields what history will
    /// carry, not the worktree's smudged form.
    ///
    /// Unmerged paths (no stage-0 entry) are skipped deliberately: git refuses
    /// to commit with unmerged paths before any hook runs, so the fence never
    /// meets one.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`].
    pub fn staged_divergence(&self) -> Result<Vec<StagedPath>, GitFail> {
        self.staged_divergence_inner(None)
    }

    /// [`Repo::staged_divergence`] narrowed to `paths` (workspace-relative
    /// paths under [`Repo::root`]): git inspects only those pathspecs and reads
    /// blobs only for diverged paths under them, so unrelated worktree edits on
    /// a busy checkout are never touched.
    ///
    /// # Errors
    /// As [`Repo::staged_divergence`].
    pub fn staged_divergence_paths(&self, paths: &[String]) -> Result<Vec<StagedPath>, GitFail> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.staged_divergence_inner(Some(paths))
    }

    /// The names alone of [`Repo::staged_divergence`], sorted: no blob is read.
    /// [`Repo::index_bytes`] answers what the index holds at the ones a caller
    /// needs.
    ///
    /// # Errors
    /// As [`Repo::staged_divergence`].
    pub fn staged_divergence_names(&self) -> Result<Vec<String>, GitFail> {
        self.require_repo()?;
        let prefix = self.rev_parse("--show-prefix")?;
        self.diverged_names(None, &prefix)
    }

    /// What the index holds at each of `paths` (relative to [`Repo::root`]):
    /// its bytes, or `None` where it holds no entry. A recorded nested
    /// repository has no bytes and is left out. One `git ls-files` and one
    /// `git cat-file --batch`, however many paths are asked.
    ///
    /// # Errors
    /// As [`Repo::staged_divergence`].
    pub fn index_bytes(&self, paths: &[String]) -> Result<Vec<StagedPath>, GitFail> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.require_repo()?;
        let prefix = self.rev_parse("--show-prefix")?;
        self.index_bytes_under(paths, &prefix)
    }

    /// Whether the commit's staged paths (index against `HEAD`, or all indexed
    /// paths on an unborn branch) include any of `paths` (workspace-relative).
    /// Covers added, modified, deleted, symlink, gitlink, and unmerged entries
    /// without reading file bytes or consulting the worktree.
    ///
    /// # Errors
    /// As [`Repo::staged_divergence`].
    pub fn staged_changes_any(&self, paths: &[String]) -> Result<bool, GitFail> {
        if paths.is_empty() {
            return Ok(false);
        }
        self.require_repo()?;
        let mut args: Vec<&str> = if self.head_exists()? {
            vec!["diff-index", "--cached", "-z", "--name-only", "HEAD", "--"]
        } else {
            vec!["ls-files", "--full-name", "-z", "--"]
        };
        args.extend(paths.iter().map(String::as_str));
        Ok(!self.nul_paths(&args, "diff-index --cached")?.is_empty())
    }

    /// The stage-0 index blob oid for each of `paths` (relative to
    /// [`Repo::root`]), or `None` where the index carries no regular blob entry
    /// (untracked, removed from the index, unmerged, symlink, or a gitlink
    /// submodule). Batched through [`Repo::index_entries`] so a workspace below
    /// the repository top still resolves its repo-relative index entries in one
    /// `git ls-files` call.
    ///
    /// # Errors
    /// As [`Repo::staged_divergence`].
    pub fn index_blob_oids(&self, paths: &[&Path]) -> Result<Vec<Option<String>>, GitFail> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.require_repo()?;
        let prefix = self.rev_parse("--show-prefix")?;
        let full: Vec<String> = paths
            .iter()
            .map(|path| format!("{prefix}{}", normalize_rel_str(self.relative(path))))
            .collect();
        let staged = self.index_entries(&full)?;
        Ok(full
            .iter()
            .map(|path| {
                staged
                    .get(path)
                    .filter(|entry| entry.is_regular_file)
                    .map(|entry| entry.oid.clone())
            })
            .collect())
    }

    fn staged_divergence_inner(
        &self,
        scope: Option<&[String]>,
    ) -> Result<Vec<StagedPath>, GitFail> {
        self.require_repo()?;
        let prefix = self.rev_parse("--show-prefix")?;
        let names = self.diverged_names(scope, &prefix)?;
        if names.is_empty() {
            return Ok(Vec::new());
        }
        self.index_bytes_under(&names, &prefix)
    }

    /// Every path under this handle's root where the index differs from the
    /// worktree, or drops what `HEAD` carries. git answers repo-relative; this
    /// handle may be rooted below the top level, and `prefix` maps one onto the
    /// other.
    fn diverged_names(
        &self,
        scope: Option<&[String]>,
        prefix: &str,
    ) -> Result<Vec<String>, GitFail> {
        let mut candidates: Vec<String> = Vec::new();
        // Worktree-vs-index: every path whose worktree bytes are not the index's,
        // including one deleted from the worktree while the index still carries it.
        let mut diff_files: Vec<&str> = vec!["diff-files", "-z", "--name-only"];
        if let Some(paths) = scope {
            diff_files.push("--");
            diff_files.extend(paths.iter().map(String::as_str));
        }
        candidates.extend(self.nul_paths(&diff_files, "diff-files")?);
        // Index-vs-HEAD deletions: a path this commit REMOVES. `diff-files` cannot
        // see it — once the entry leaves the index the worktree copy is untracked,
        // so nothing compares it against anything.
        if self.head_exists()? {
            let mut diff_index: Vec<&str> = vec![
                "diff-index",
                "--cached",
                "-z",
                "--diff-filter=D",
                "--name-only",
                "HEAD",
            ];
            if let Some(paths) = scope {
                diff_index.push("--");
                diff_index.extend(paths.iter().map(String::as_str));
            }
            candidates.extend(self.nul_paths(&diff_index, "diff-index --cached")?);
        }
        candidates.sort();
        candidates.dedup();
        // A path outside this handle's root is another workspace's.
        Ok(candidates
            .iter()
            .filter_map(|path| strip_prefix(path, prefix))
            .collect())
    }

    fn index_bytes_under(
        &self,
        paths: &[String],
        prefix: &str,
    ) -> Result<Vec<StagedPath>, GitFail> {
        // git's OWN answer to "is this path in the index, and as which blob" —
        // never inferred from a `cat-file` failure, which would read a refusal for
        // any other reason as "this commit removes the file" and weaken the check.
        let full: Vec<String> = paths.iter().map(|rel| format!("{prefix}{rel}")).collect();
        let staged = self.index_entries(&full)?;

        let oids: Vec<&str> = staged
            .values()
            .filter(|entry| !entry.is_repository)
            .map(|entry| entry.oid.as_str())
            .collect();
        let blobs = self.blobs_at(&oids)?;
        let mut bytes_of: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        for (oid, blob) in oids.into_iter().zip(blobs) {
            let Some(bytes) = blob else {
                return Err(GitFail::Unexpected {
                    what: "cat-file --batch".to_owned(),
                    detail: format!("the index names blob {oid}, and the store has no such blob"),
                });
            };
            bytes_of.insert(oid, bytes);
        }

        let mut out = Vec::new();
        for (rel, path) in paths.iter().zip(&full) {
            match staged.get(path) {
                Some(entry) if entry.is_repository => {}
                Some(entry) => {
                    out.push((rel.clone(), bytes_of.get(entry.oid.as_str()).cloned()));
                }
                None => out.push((rel.clone(), None)),
            }
        }
        Ok(out)
    }

    /// Whether `HEAD` resolves — `Ok(false)` only on a genuine unborn branch
    /// (`rev-parse --verify --quiet HEAD` exits 1 with empty stderr and
    /// `symbolic-ref --quiet HEAD` succeeds). A corrupt or unreadable `HEAD`
    /// ref, signal kill, or other git failure returns `Err(GitFail::...)`
    /// rather than masquerading as an unborn branch.
    fn head_exists(&self) -> Result<bool, GitFail> {
        let mut cmd = self.command();
        cmd.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        let out = cmd.output().map_err(|source| GitFail::Spawn {
            program: self.program.clone(),
            source,
        })?;
        if out.status.success() {
            return Ok(true);
        }
        if out.status.code() == Some(1) && out.stderr.is_empty() {
            let mut sym = self.command();
            sym.args(["symbolic-ref", "--quiet", "HEAD"]);
            let sym_out = sym.output().map_err(|source| GitFail::Spawn {
                program: self.program.clone(),
                source,
            })?;
            if sym_out.status.success() {
                return Ok(false);
            }
            return self.harvest(sym_out, "symbolic-ref HEAD").map(|_| false);
        }
        self.harvest(out, "rev-parse --verify HEAD").map(|_| false)
    }

    /// The stage-0 index entries among `paths`, by repo-relative path, in ONE
    /// `git ls-files` call. Deduplicates `paths`, narrows by `:(top,literal)`
    /// pathspecs for small batches (<= 64 unique paths), and runs one
    /// unfiltered `ls-files --full-name -s -z` filtered in memory for larger
    /// sets. `--full-name` prints repo-relative paths even from a nested root,
    /// and [`Repo::command`] clears inherited global pathspec variables so
    /// `:(top,literal)` stays active under `git --literal-pathspecs commit`,
    /// `--glob-pathspecs`, `--noglob-pathspecs`, or `--icase-pathspecs`.
    fn index_entries(&self, paths: &[String]) -> Result<BTreeMap<String, IndexEntry>, GitFail> {
        let mut wanted: HashSet<&str> = HashSet::new();
        let mut unique: Vec<&str> = Vec::new();
        for path in paths {
            if wanted.insert(path.as_str()) {
                unique.push(path.as_str());
            }
        }
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }
        let narrow = unique.len() <= 64;
        let mut cmd = self.command();
        cmd.args(["ls-files", "--full-name", "-s", "-z"]);
        if narrow {
            cmd.arg("--");
            for path in &unique {
                cmd.arg(format!(":(top,literal){path}"));
            }
        }
        let stdout = self.run(cmd, "ls-files -s")?;
        let mut out = BTreeMap::new();
        for record in stdout.split(|b| *b == 0) {
            if record.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(record);
            // `<mode> SP <oid> SP <stage> TAB <path>`
            let Some((meta, path)) = text.split_once('\t') else {
                continue;
            };
            if !wanted.contains(path) {
                continue;
            }
            let mut fields = meta.split(' ');
            let (Some(mode), Some(oid), Some(stage)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if stage != "0" {
                continue; // unmerged — see the doc comment on `staged_divergence`
            }
            if !is_oid(oid) {
                return Err(GitFail::Unexpected {
                    what: "ls-files -s".to_owned(),
                    detail: format!("index entry oid is not an object id: {oid:?}"),
                });
            }
            out.insert(
                path.to_owned(),
                IndexEntry {
                    oid: oid.to_ascii_lowercase(),
                    is_repository: mode == "160000",
                    is_regular_file: mode == "100644" || mode == "100755",
                },
            );
        }
        Ok(out)
    }

    /// A NUL-separated `--name-only` answer as repo-relative paths. `-z` is not
    /// optional: without it git quotes and escapes unusual paths, and a quoted
    /// path matches no index entry.
    fn nul_paths(&self, args: &[&str], what: &str) -> Result<Vec<String>, GitFail> {
        let mut cmd = self.command();
        cmd.env("GIT_LITERAL_PATHSPECS", "1");
        cmd.args(args);
        let stdout = self.run(cmd, what)?;
        Ok(stdout
            .split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect())
    }

    /// The **common** git directory — `git rev-parse --git-common-dir`, made
    /// absolute against [`Repo::root`].
    ///
    /// The COMMON dir, not the git dir: a linked worktree has its own
    /// `--git-dir` and shares `--git-common-dir`; `hooks/` lives under the
    /// shared one, so N worktrees sit behind ONE hook directory.
    ///
    /// This answer ignores `core.hooksPath` — [`Repo::hooks_path`] is the other
    /// half, and a caller that means "where do hooks run from" needs both.
    ///
    /// # Errors
    /// As [`Repo::blob_oid`]; [`GitFail::Unexpected`] when git prints no path.
    pub fn common_dir(&self) -> Result<PathBuf, GitFail> {
        let text = self.rev_parse("--git-common-dir")?;
        Ok(self.absolutize(PathBuf::from(text)))
    }

    /// The top-level directory of the **worktree** this handle's root sits in —
    /// `git rev-parse --show-toplevel`.
    ///
    /// The comparison partner for a caller holding a workspace root of its own:
    /// when the two disagree, "this repository" and "this workspace" name
    /// different directories and any per-root install is guessing which one the
    /// operator meant.
    ///
    /// # Errors
    /// As [`Repo::common_dir`].
    pub fn top_level(&self) -> Result<PathBuf, GitFail> {
        let text = self.rev_parse("--show-toplevel")?;
        Ok(self.absolutize(PathBuf::from(text)))
    }

    /// The top level of every worktree of this repository, the main one first,
    /// this handle's own included: `git worktree list --porcelain -z`.
    ///
    /// # Errors
    /// As [`Repo::common_dir`].
    pub fn worktrees(&self) -> Result<Vec<PathBuf>, GitFail> {
        let mut cmd = self.command();
        cmd.args(["worktree", "list", "--porcelain", "-z"]);
        let stdout = self.run(cmd, "worktree list")?;
        Ok(stdout
            .split(|b| *b == 0)
            .filter_map(|line| line.strip_prefix(b"worktree "))
            .map(|path| PathBuf::from(String::from_utf8_lossy(path).into_owned()))
            .collect())
    }

    /// The configured `core.hooksPath`, or `None` when the repository leaves it
    /// unset — `git config --get core.hooksPath`, resolved against
    /// [`Repo::root`] when it is relative (git resolves it against the worktree
    /// top-level, which is where it runs hooks from).
    ///
    /// **Set means git does not run `$GIT_COMMON_DIR/hooks` at all.** Anything
    /// written there is a silent no-op, so a caller installing a hook has to ask
    /// this before it writes, not after.
    ///
    /// # Errors
    /// As [`Repo::common_dir`]. `git config`'s documented "key not found" (exit
    /// 1, nothing on stderr) is the `None` answer and never an error — but a
    /// higher exit, which `git config` reserves for a malformed section or an
    /// unreadable config file, degrades typed like any other refusal.
    pub fn hooks_path(&self) -> Result<Option<PathBuf>, GitFail> {
        let mut cmd = self.command();
        cmd.args(["config", "--get", "core.hooksPath"]);
        let what = "config --get core.hooksPath";
        let out = cmd.output().map_err(|source| GitFail::Spawn {
            program: self.program.clone(),
            source,
        })?;
        // `git config --get` exits 1 for "the key is not set" and reserves 2+
        // for real failures (invalid section, unreadable file). Treating every
        // non-zero as absence would report a broken config as a clean repo.
        if out.status.code() == Some(1) && out.stderr.is_empty() {
            return Ok(None);
        }
        let stdout = self.harvest(out, what)?;
        let text = String::from_utf8_lossy(&stdout).trim().to_owned();
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.absolutize(PathBuf::from(text))))
    }

    /// The superproject's working tree when this repository is a **submodule**
    /// of one — `git rev-parse --show-superproject-working-tree` — and `None`
    /// when it is not.
    ///
    /// Asked of git directly rather than testing whether `.git` is a file: a
    /// linked worktree's `.git` is a file too, and an old-style submodule has a
    /// real `.git` directory.
    ///
    /// # Errors
    /// As [`Repo::common_dir`].
    pub fn superproject(&self) -> Result<Option<PathBuf>, GitFail> {
        let text = self.rev_parse("--show-superproject-working-tree")?;
        // Empty is the documented "not a submodule" answer, not a missing one.
        Ok((!text.is_empty()).then(|| self.absolutize(PathBuf::from(text))))
    }

    /// One `git rev-parse <flag>`, trimmed. The shared body of the three path
    /// queries above so they cannot drift in how they read git's answer.
    fn rev_parse(&self, flag: &str) -> Result<String, GitFail> {
        let mut cmd = self.command();
        cmd.args(["rev-parse", flag]);
        let stdout = self.run(cmd, &format!("rev-parse {flag}"))?;
        Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
    }

    /// Git answers `--git-common-dir` relative to the directory it ran in,
    /// which is [`Repo::root`] (every call is `git -C <root>`). An absolute
    /// answer is returned as given.
    fn absolutize(&self, path: PathBuf) -> PathBuf {
        if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        }
    }

    /// `git -C <root>` with a C locale, so a fatal's wording is the one
    /// [`NOT_A_REPO`] matches on any operator's machine, and with inherited
    /// repository-local `GIT_*` variables sanitized so hooks (especially from a
    /// linked worktree) cannot point a mounted root at the committing
    /// repository or corrupt a nested root's prefix while still preserving
    /// `GIT_INDEX_FILE` for the committing repository itself. On Linux, when
    /// [`set_child_pdeathsig`] is enabled (by `mrd check`), sets
    /// `PR_SET_PDEATHSIG` to `SIGTERM` in `pre_exec` so child `git` processes
    /// never outlive a `SIGKILL`ed / OOM-killed check. Off by default so the
    /// resident daemon keeps `posix_spawn`.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.arg("-C").arg(&self.root).env("LC_ALL", "C");
        for var in GIT_PATHSPEC_ENV_VARS {
            cmd.env_remove(var);
        }
        self.sanitize_git_env(&mut cmd);
        #[cfg(target_os = "linux")]
        if CHILD_PDEATHSIG.load(Ordering::Relaxed) {
            use std::os::unix::process::CommandExt as _;
            // SAFETY: `getpid`/`getppid`/`prctl`/`_exit` are async-signal-safe
            // syscalls on Linux; `parent_pid` is captured before `fork`.
            let parent_pid = unsafe { linux_sys::getpid() };
            unsafe {
                cmd.pre_exec(move || {
                    const PR_SET_PDEATHSIG: std::ffi::c_int = 1;
                    const SIGTERM: std::ffi::c_int = 15;
                    let _ = linux_sys::prctl(PR_SET_PDEATHSIG, SIGTERM, 0, 0, 0);
                    if linux_sys::getppid() != parent_pid {
                        linux_sys::_exit(128 + SIGTERM);
                    }
                    Ok(())
                });
            }
        }
        cmd
    }

    fn sanitize_git_env(&self, cmd: &mut Command) {
        if !any_local_git_env_set() {
            return;
        }
        for var in GIT_LOCATION_ENV_VARS {
            cmd.env_remove(var);
        }
        let cwd = std::env::current_dir().ok();
        let inherited_git_dir = non_empty_env("GIT_DIR");
        let inherited_index_file = non_empty_env("GIT_INDEX_FILE");
        match plan_inherited_git_env(
            &self.root,
            cwd.as_deref(),
            inherited_git_dir.as_deref(),
            inherited_index_file.as_deref(),
        ) {
            InheritedEnvPlan::IsolateForeign => {
                for var in GIT_FOREIGN_LOCAL_ENV_VARS {
                    cmd.env_remove(var);
                }
            }
            InheritedEnvPlan::KeepCommitting { index_file } => match index_file {
                Some(idx) => {
                    cmd.env("GIT_INDEX_FILE", idx);
                }
                None => {
                    cmd.env_remove("GIT_INDEX_FILE");
                }
            },
        }
    }

    fn hash_object(&self, path: &Path, write: bool) -> Result<String, GitFail> {
        // Read-only `hash-object` answers OUTSIDE a repository too — an oid
        // with no `.gitattributes` context is a number about nothing. Ask for
        // the git dir first so a non-repo root degrades typed.
        let rel = self.relative(path);
        let skip_annex =
            self.should_skip_annex_single(rel, file_is_annex_pointer(&self.root.join(rel)))?;

        let mut cmd = self.command();
        if skip_annex {
            disable_annex_filter(&mut cmd);
        }
        cmd.arg("hash-object");
        if write {
            cmd.arg("-w");
        }
        cmd.arg("--").arg(rel);
        let what = if write {
            "hash-object -w"
        } else {
            "hash-object"
        };
        let stdout = self.run(cmd, what)?;
        let text = std::str::from_utf8(&stdout).unwrap_or_default().trim();
        if !is_oid(text) {
            return Err(GitFail::Unexpected {
                what: what.to_owned(),
                detail: format!("output is not an object id: {text:?}"),
            });
        }
        Ok(text.to_ascii_lowercase())
    }

    /// Whether a single-path `hash-object` call may safely disable
    /// `filter.annex.*` (`docs/wire-contract.md` § A.3). Always verifies the
    /// repository first so non-repo / absent-git calls degrade identically.
    fn should_skip_annex_single(
        &self,
        rel: &Path,
        content_is_pointer: bool,
    ) -> Result<bool, GitFail> {
        self.require_repo()?;
        if content_is_pointer || !self.annex_config_allows_bypass()? {
            return Ok(false);
        }
        if !self.annex_is_noop_for(rel)? || self.annex_branch_config_overrides() {
            return Ok(false);
        }
        let Some(entries) = self.index_entries_for(&[rel]) else {
            return Ok(false);
        };
        if entries.is_empty() {
            return Ok(true);
        }
        if entries.len() != 1 {
            return Ok(false);
        }
        let Some(IndexEntryState::Regular(oid)) = entries.values().next() else {
            return Ok(false);
        };
        let Some(pointers) = self.oids_that_may_be_annex_pointers(&[oid.as_str()]) else {
            return Ok(false);
        };
        Ok(pointers.get(oid).copied() == Some(false))
    }

    /// Whether git config enables `filter.annex.{process,clean}` and sets
    /// neither `annex.largefiles` nor `annex.gitaddtoannex` (which outrank
    /// `.gitattributes`). Non-annex repositories exit `1` here and skip
    /// `check-attr`, `ls-files`, and `cat-file` altogether.
    fn annex_config_allows_bypass(&self) -> Result<bool, GitFail> {
        let mut cmd = self.command();
        cmd.args([
            "config",
            "--get-regexp",
            r"^(filter\.annex\.(process|clean)|annex\.largefiles|annex\.gitaddtoannex)$",
        ]);
        let out = cmd.output().map_err(|source| GitFail::Spawn {
            program: self.program.clone(),
            source,
        })?;
        if out.status.code() == Some(1) && out.stderr.is_empty() {
            return Ok(false);
        }
        match self.harvest(out, "config --get-regexp") {
            Ok(stdout) => Ok(parse_annex_config(&stdout)),
            Err(err @ (GitFail::Spawn { .. } | GitFail::NotARepo { .. })) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// Whether `git-annex:config.log` sets a global `annex.largefiles` or
    /// `annex.gitaddtoannex` value (which also outranks `.gitattributes`).
    /// Conservative: returns `true` on any read/parse failure other than
    /// object absence.
    fn annex_branch_config_overrides(&self) -> bool {
        let mut cmd = self.command();
        cmd.env(NO_LAZY_FETCH, "1").args(["cat-file", "--batch"]);
        let Ok(stdout) =
            self.run_with_stdin(cmd, "cat-file --batch", b"git-annex:config.log\n".to_vec())
        else {
            return true;
        };
        let Ok(answers) = parse_batch_stream(&stdout) else {
            return true;
        };
        match answers.first() {
            Some(Some(blob)) => annex_config_log_overrides(&blob.bytes),
            Some(None) => false,
            None => true,
        }
    }

    /// For each candidate path in `rels`, whether its git index entry is safe
    /// to bypass `filter=annex` (absent from index, or a single stage-0
    /// regular-file blob that is locally present and not an annex pointer).
    fn paths_safe_to_bypass_index(&self, rels: &[&Path]) -> HashMap<Vec<u8>, bool> {
        let mut safe = HashMap::new();
        if rels.is_empty() {
            return safe;
        }
        let Some(entries) = self.index_entries_for(rels) else {
            return safe;
        };
        let mut unique_oids: Vec<&str> = entries
            .values()
            .filter_map(|state| match state {
                IndexEntryState::Regular(oid) => Some(oid.as_str()),
                IndexEntryState::Conservative => None,
            })
            .collect();
        unique_oids.sort_unstable();
        unique_oids.dedup();

        let Some(pointers) = self.oids_that_may_be_annex_pointers(&unique_oids) else {
            return safe;
        };
        for rel in rels {
            let key = normalize_rel_bytes(rel);
            let ok = match entries.get(key) {
                None => true,
                Some(IndexEntryState::Conservative) => false,
                Some(IndexEntryState::Regular(oid)) => pointers.get(oid).copied() == Some(false),
            };
            safe.insert(key.to_vec(), ok);
        }
        safe
    }

    /// Stage-0 index entries for `rels` (matched literally, never as globs),
    /// keyed by repo-root-relative (to [`Repo::root`]) path bytes.
    fn index_entries_for(&self, rels: &[&Path]) -> Option<HashMap<Vec<u8>, IndexEntryState>> {
        let mut out = HashMap::new();
        for chunk in rels.chunks(256) {
            let mut cmd = self.command();
            cmd.args(["--literal-pathspecs", "ls-files", "-s", "-z", "--"]);
            for rel in chunk {
                cmd.arg(rel);
            }
            let stdout = self.run(cmd, "ls-files -s").ok()?;
            for record in stdout.split(|b| *b == 0) {
                if record.is_empty() {
                    continue;
                }
                let tab = record.iter().position(|b| *b == b'\t')?;
                let path_bytes = record[tab + 1..].to_vec();
                let fields: Vec<&[u8]> = record[..tab].split(|b| *b == b' ').collect();
                let state = match fields.as_slice() {
                    [mode, oid, b"0"]
                        if (*mode == b"100644" || *mode == b"100755")
                            && std::str::from_utf8(oid).is_ok_and(is_oid) =>
                    {
                        let oid_str = std::str::from_utf8(oid).ok()?;
                        IndexEntryState::Regular(oid_str.to_ascii_lowercase())
                    }
                    _ => IndexEntryState::Conservative,
                };
                out.entry(path_bytes)
                    .and_modify(|slot| *slot = IndexEntryState::Conservative)
                    .or_insert(state);
            }
        }
        Some(out)
    }

    /// For each blob `oid` in `oids`, whether it could be an annex pointer:
    /// `false` only when locally present as a blob whose size exceeds
    /// [`MAX_ANNEX_POINTER_FILE_BYTES`] or whose bytes fail
    /// [`is_annex_pointer`]. Uses `GIT_NO_LAZY_FETCH=1`.
    fn oids_that_may_be_annex_pointers(&self, oids: &[&str]) -> Option<HashMap<String, bool>> {
        let mut out = HashMap::with_capacity(oids.len());
        if oids.is_empty() {
            return Some(out);
        }
        let infos = self.object_info(oids).ok()?;
        let mut small = Vec::new();
        for (oid, info) in oids.iter().zip(infos) {
            match info {
                Some(info) if info.kind == "blob" && info.size > MAX_ANNEX_POINTER_FILE_BYTES => {
                    out.insert((*oid).to_owned(), false);
                }
                Some(info) if info.kind == "blob" => {
                    small.push(*oid);
                }
                _ => {
                    out.insert((*oid).to_owned(), true);
                }
            }
        }
        if !small.is_empty() {
            let mut query = String::new();
            for oid in &small {
                query.push_str(oid);
                query.push('\n');
            }
            let mut cmd = self.command();
            cmd.env(NO_LAZY_FETCH, "1").args(["cat-file", "--batch"]);
            let stdout = self
                .run_with_stdin(cmd, "cat-file --batch", query.into_bytes())
                .ok()?;
            let answers = parse_batch_stream(&stdout).ok()?;
            if answers.len() != small.len() {
                return None;
            }
            for (oid, answer) in small.into_iter().zip(answers) {
                let is_ptr = match answer {
                    Some(blob) => is_annex_pointer(&blob.bytes),
                    None => true,
                };
                out.insert(oid.to_owned(), is_ptr);
            }
        }
        Some(out)
    }

    /// Whether `git check-attr` assigns both `filter=annex` and
    /// `annex.largefiles=nothing` to `rel`. Any non-repo / absent-git refusal
    /// propagates; other `check-attr` refusals fall back conservatively to
    /// `false`.
    fn annex_is_noop_for(&self, rel: &Path) -> Result<bool, GitFail> {
        let mut cmd = self.command();
        cmd.args(["check-attr", "-z", "filter", "annex.largefiles", "--"])
            .arg(rel);
        match self.run(cmd, "check-attr") {
            Ok(stdout) => Ok(parse_check_attr_flags(&stdout, 1).is_some_and(|flags| flags[0])),
            Err(err @ (GitFail::Spawn { .. } | GitFail::NotARepo { .. })) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// Batched [`Repo::annex_is_noop_for`] over `rels`, in input order, via
    /// one `git check-attr -z --stdin` child. `None` on any refusal or
    /// unexpected output shape (conservative fallback: keep `filter=annex`).
    fn annex_noop_flags(&self, rels: &[&Path]) -> Option<Vec<bool>> {
        if rels.is_empty() {
            return Some(Vec::new());
        }
        let mut stdin = Vec::new();
        for rel in rels {
            let text = rel.to_str()?;
            if text.contains('\0') {
                return None;
            }
            stdin.extend_from_slice(text.as_bytes());
            stdin.push(0);
        }
        let mut cmd = self.command();
        cmd.args(["check-attr", "-z", "--stdin", "filter", "annex.largefiles"]);
        let stdout = self.run_with_stdin(cmd, "check-attr --stdin", stdin).ok()?;
        parse_check_attr_flags(&stdout, rels.len())
    }

    /// The one-spawn repository guard: `git rev-parse --git-dir` succeeds only
    /// inside a repository, so its failure is the typed
    /// [`GitFail::NotARepo`] every entry point degrades through.
    fn require_repo(&self) -> Result<(), GitFail> {
        let mut cmd = self.command();
        cmd.args(["rev-parse", "--git-dir"]);
        self.run(cmd, "rev-parse --git-dir")?;
        Ok(())
    }

    /// An absolute path inside the root becomes repo-relative; anything else is
    /// passed to git as given (git resolves it against `-C <root>`).
    fn relative<'p>(&self, path: &'p Path) -> &'p Path {
        path.strip_prefix(&self.root).unwrap_or(path)
    }

    fn run(&self, mut cmd: Command, what: &str) -> Result<Vec<u8>, GitFail> {
        let out = cmd.output().map_err(|source| GitFail::Spawn {
            program: self.program.clone(),
            source,
        })?;
        self.harvest(out, what)
    }

    fn run_with_stdin(
        &self,
        mut cmd: Command,
        what: &str,
        stdin: Vec<u8>,
    ) -> Result<Vec<u8>, GitFail> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| GitFail::Spawn {
                program: self.program.clone(),
                source,
            })?;
        // Feed stdin from a thread: a large query and a large answer would
        // otherwise deadlock on the pipe buffers (we write while git writes).
        let mut pipe = child.stdin.take().ok_or_else(|| GitFail::Unexpected {
            what: what.to_owned(),
            detail: "child stdin was not piped".to_owned(),
        })?;
        let feeder = std::thread::spawn(move || pipe.write_all(&stdin));
        let out = child.wait_with_output().map_err(|source| GitFail::Io {
            what: what.to_owned(),
            source,
        })?;
        match feeder.join() {
            Ok(Ok(())) => {}
            // A broken pipe here means git exited early; its own status and
            // stderr below are the honest report, so only a real write error
            // that outlived a SUCCESSFUL git run is surfaced as I/O.
            Ok(Err(source)) => {
                if out.status.success() {
                    return Err(GitFail::Io {
                        what: what.to_owned(),
                        source,
                    });
                }
            }
            Err(_) => {
                return Err(GitFail::Unexpected {
                    what: what.to_owned(),
                    detail: "the stdin feeder thread panicked".to_owned(),
                });
            }
        }
        self.harvest(out, what)
    }

    fn harvest(&self, out: Output, what: &str) -> Result<Vec<u8>, GitFail> {
        if out.status.success() {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if stderr.contains(NOT_A_REPO) {
            return Err(GitFail::NotARepo {
                root: self.root.clone(),
            });
        }
        Err(GitFail::Refused {
            what: what.to_owned(),
            status: out.status.code(),
            stderr,
        })
    }
}

/// What git knows about one object in its database: its type (`blob`, `tree`,
/// `commit`, `tag`) and its size in bytes — the byte count the vibe-debt gauge
/// sums without a second git call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    /// Git's object type word, verbatim.
    pub kind: String,
    /// The object's size in bytes, as git reports it.
    pub size: u64,
}

/// One answered `<rev>:<path>` spec — the object's id AND its bytes, both taken
/// from the ONE `cat-file --batch` stream that answered the query
/// ([`Repo::blobs_with_oids_at`]).
///
/// The pair is one value because the two halves answer one question that
/// separates badly: a caller that recovers content from history and must then
/// name the durable object carrying it needs git's id for THESE bytes, and
/// re-hashing them locally asks a filtered question instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobAt {
    /// The object id git printed for this spec, verbatim.
    pub oid: String,
    /// The object's bytes, exactly as git stores them.
    pub bytes: Vec<u8>,
}

/// What one commit did to one path — the unit of recorded history.
///
/// Every field is git's own answer, quoted rather than derived: the engine does
/// not date a write, attribute one, or decide what changed. It asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    /// The full commit id that recorded this write.
    pub commit: String,
    /// The commit's author NAME, as git spells it — deliberately without the
    /// email: the name is the field that can equal an identity a page declares
    /// (a task's `owner:`), and `Name <email>` never equals one. The engine
    /// holds no email-to-handle mapping and does not invent one.
    pub author: String,
    /// The author date, ISO-8601 with offset (git's `%aI`).
    pub now: String,
    /// The repo-relative path this commit recorded. For a rename or a copy this
    /// is the DESTINATION — the path whose bytes exist at this commit.
    pub path: String,
    /// What the commit did to the path.
    pub status: ChangeStatus,
}

/// What a commit did to a path, collapsed to the three states a reader can act
/// on. Git's fuller alphabet (`R`, `C`, `T`, `U`, `X`) all land on
/// [`ChangeStatus::Modified`]: each leaves bytes at the destination path, which
/// is the fact a caller reading those bytes needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    /// The path did not exist before this commit (`A`).
    Added,
    /// The path existed before and after (`M`, and every other letter).
    Modified,
    /// The path existed before and not after (`D`).
    Deleted,
}

impl ChangeStatus {
    /// Read git's `--name-status` letter. The score suffix on `R100` / `C75` is
    /// ignored — similarity is not one of the three states.
    fn of(token: &str) -> ChangeStatus {
        match token.as_bytes().first() {
            Some(b'A') => ChangeStatus::Added,
            Some(b'D') => ChangeStatus::Deleted,
            _ => ChangeStatus::Modified,
        }
    }

    /// The word this status is spelled with on a rendered surface.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeStatus::Added => "create",
            ChangeStatus::Modified => "splice",
            ChangeStatus::Deleted => "remove",
        }
    }
}

/// A git call that did not produce an answer. Every variant is an honest
/// degradation: the caller learns what failed and never receives a sha the
/// engine made up.
#[derive(Debug)]
pub enum GitFail {
    /// Git could not be run at all — absent from `PATH`, or not executable.
    Spawn {
        /// The program that could not be run.
        program: OsString,
        /// The underlying spawn error.
        source: io::Error,
    },
    /// The handle's root is not a git repository (git's `not a git repository`
    /// fatal). The anchoring check degrades; it never fabricates a state.
    NotARepo {
        /// The root that is not a repository.
        root: PathBuf,
    },
    /// Git ran and refused: a missing path, a path outside the work tree, a
    /// corrupt object database.
    Refused {
        /// The plumbing call, as spelled on the command line.
        what: String,
        /// Git's exit status, or `None` when a signal killed it.
        status: Option<i32>,
        /// Git's stderr, trimmed.
        stderr: String,
    },
    /// The caller passed something that is not a hex object id. Refused
    /// **before** git is spawned: `cat-file` resolves revisions, so a ref name
    /// would silently answer a different question.
    BadOid {
        /// The rejected spelling.
        oid: String,
    },
    /// An I/O error while talking to a git process that otherwise succeeded.
    Io {
        /// The plumbing call being run.
        what: String,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// Git succeeded but its output was not the documented shape — a wrapper
    /// script, or a git old enough to disagree with the parser.
    Unexpected {
        /// The plumbing call being run.
        what: String,
        /// What was wrong with the output.
        detail: String,
    },
}

impl fmt::Display for GitFail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { program, source } => {
                write!(f, "cannot run `{}` ({source})", program.to_string_lossy())
            }
            Self::NotARepo { root } => {
                write!(f, "not a git repository: {}", root.display())
            }
            Self::Refused {
                what,
                status,
                stderr,
            } => match status {
                Some(code) => write!(f, "`git {what}` failed (exit {code}): {stderr}"),
                None => write!(f, "`git {what}` was killed by a signal: {stderr}"),
            },
            Self::BadOid { oid } => write!(f, "not a git object id: {oid:?}"),
            Self::Io { what, source } => write!(f, "i/o error talking to `git {what}` ({source})"),
            Self::Unexpected { what, detail } => {
                write!(f, "unexpected `git {what}` output: {detail}")
            }
        }
    }
}

impl std::error::Error for GitFail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The oid in git's `fatal: could not fetch <oid> from promisor remote` — what
/// an older git says, with lazy fetching off, about an absent object a
/// promisor pack promises.
fn unfetched_promise(stderr: &str) -> Option<&str> {
    let rest = stderr.split("could not fetch ").nth(1)?;
    let oid = rest.split(" from promisor remote").next()?.trim();
    is_oid(oid).then_some(oid)
}

/// One `cat-file --batch-check` line: `<oid> <type> <size>`, or `<oid> missing`.
fn parse_batch_line(line: &str) -> Result<Option<ObjectInfo>, GitFail> {
    let mut parts = line.split(' ');
    let (Some(_oid), Some(second)) = (parts.next(), parts.next()) else {
        return Err(GitFail::Unexpected {
            what: "cat-file --batch-check".to_owned(),
            detail: format!("unparseable line: {line:?}"),
        });
    };
    if second == "missing" || second == "ambiguous" {
        return Ok(None);
    }
    let size = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| GitFail::Unexpected {
            what: "cat-file --batch-check".to_owned(),
            detail: format!("line carries no size: {line:?}"),
        })?;
    Ok(Some(ObjectInfo {
        kind: second.to_owned(),
        size,
    }))
}

/// The whole `cat-file --batch` stream: one answer per spec, in order. An
/// answer is `<oid> <type> <size>\n<size bytes>\n`, or a one-line
/// `<spec> missing` / `<spec> ambiguous` — which is a real answer ("that spec
/// resolves to nothing"), never a failure.
///
/// The size header is what makes this parseable at all: content can carry
/// newlines and NULs, so the byte count is read first and the contents are taken
/// by length, never scanned for a terminator.
fn parse_batch_stream(stream: &[u8]) -> Result<Vec<Option<BlobAt>>, GitFail> {
    let unexpected = |detail: String| GitFail::Unexpected {
        what: "cat-file --batch".to_owned(),
        detail,
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < stream.len() {
        let end = stream[at..]
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| unexpected("stream ends mid-header".to_owned()))?
            + at;
        let header = String::from_utf8_lossy(&stream[at..end]).into_owned();
        at = end + 1;

        let mut parts = header.rsplitn(3, ' ');
        let (Some(size), Some(kind), oid) = (parts.next(), parts.next(), parts.next()) else {
            return Err(unexpected(format!("unparseable header: {header:?}")));
        };
        if kind == "missing" || kind == "ambiguous" || size == "missing" || size == "ambiguous" {
            out.push(None);
            continue;
        }
        let size: usize = size
            .parse()
            .map_err(|_| unexpected(format!("header carries no size: {header:?}")))?;
        let stop = at
            .checked_add(size)
            .filter(|stop| *stop <= stream.len())
            .ok_or_else(|| unexpected(format!("stream ends mid-object: {header:?}")))?;
        // The oid is git's own answer for this spec, taken from the header it
        // already printed — never re-derived (`Repo::blobs_with_oids_at` says why).
        let oid = oid
            .ok_or_else(|| unexpected(format!("header carries no oid: {header:?}")))?
            .to_owned();
        out.push(Some(BlobAt {
            oid,
            bytes: stream[at..stop].to_vec(),
        }));
        // git writes one newline after the contents.
        at = stop + 1;
    }
    Ok(out)
}

/// Whether `text` is a hex object id — sha1 (40) or sha256 (64), the two
/// spellings git mints. The guard that keeps a ref name out of `cat-file`.
#[must_use]
pub fn is_oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A repo-relative path as a path relative to a root whose own repo-relative
/// prefix is `prefix` (git's `--show-prefix`, empty at the top level).
///
/// `None` when the path lies OUTSIDE that root: a repository holding two
/// workspaces answers about both, and a path belonging to the other one may not
/// silently acquire this root's keys.
fn strip_prefix(repo_relative: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(repo_relative.to_owned());
    }
    repo_relative.strip_prefix(prefix).map(ToOwned::to_owned)
}

/// One stage-0 index entry.
struct IndexEntry {
    oid: String,
    /// Mode `160000`: a submodule or nested checkout. The oid is a commit of
    /// that repository, which this one's object store does not hold.
    is_repository: bool,
    /// Mode `100644` or `100755`: a regular file blob (not a symlink or gitlink).
    is_regular_file: bool,
}

/// State of one path in the git index for the no-op `filter=annex` check.
enum IndexEntryState {
    /// Single stage-0 regular file (`100644` or `100755`) with its blob oid.
    Regular(String),
    /// Symlink (`120000`), unmerged (`stage != 0`), multiple entries, or other mode.
    Conservative,
}

fn normalize_rel_bytes(rel: &Path) -> &[u8] {
    rel.strip_prefix(".")
        .unwrap_or(rel)
        .as_os_str()
        .as_encoded_bytes()
}

fn normalize_rel_str(mut rel: &Path) -> std::borrow::Cow<'_, str> {
    while let Ok(stripped) = rel.strip_prefix(".") {
        rel = stripped;
    }
    rel.to_string_lossy()
}

/// Parse `git config --get-regexp` output for the annex bypass gate: returns
/// `true` only when `filter.annex.process` or `filter.annex.clean` is set to a
/// non-empty value and neither `annex.largefiles` nor `annex.gitaddtoannex` is
/// configured.
fn parse_annex_config(stdout: &[u8]) -> bool {
    let mut has_annex_filter = false;
    for line in stdout.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let (key, val) = match line.iter().position(u8::is_ascii_whitespace) {
            Some(pos) => (&line[..pos], line[pos + 1..].trim_ascii()),
            None => (line, &b""[..]),
        };
        if key == b"annex.largefiles" || key == b"annex.gitaddtoannex" {
            return false;
        }
        if (key == b"filter.annex.process" || key == b"filter.annex.clean") && !val.is_empty() {
            has_annex_filter = true;
        }
    }
    has_annex_filter
}

/// Parse `git-annex:config.log` lines (`<ts>s <key> [<value>]`) and return
/// `true` if `annex.largefiles` or `annex.gitaddtoannex` is set to a non-empty
/// value.
fn annex_config_log_overrides(bytes: &[u8]) -> bool {
    for line in bytes.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let rest = line.trim_ascii_start();
        if rest.is_empty() {
            continue;
        }
        let Some(ws1) = rest.iter().position(u8::is_ascii_whitespace) else {
            continue;
        };
        let after_ts = rest[ws1..].trim_ascii_start();
        let (key, val) = match after_ts.iter().position(u8::is_ascii_whitespace) {
            Some(pos) => (&after_ts[..pos], after_ts[pos + 1..].trim_ascii()),
            None => (after_ts, &b""[..]),
        };
        if (key == b"annex.largefiles" || key == b"annex.gitaddtoannex") && !val.is_empty() {
            return true;
        }
    }
    false
}

/// Disable git-annex's filter on a single `git` child, leaving every other
/// filter (`filter.<other>.*`, `eol`, `core.autocrlf`, `ident`) untouched.
fn disable_annex_filter(cmd: &mut Command) {
    cmd.args([
        "-c",
        "filter.annex.process=",
        "-c",
        "filter.annex.clean=",
        "-c",
        "filter.annex.smudge=",
        "-c",
        "filter.annex.required=false",
    ]);
}

/// Maximum byte length of a single-line git-annex pointer file we guard
/// against bypassing (plus optional `\r\n`).
const MAX_ANNEX_POINTER_LEN: usize = 4096;
const MAX_ANNEX_POINTER_FILE_BYTES: u64 = 4098;

/// Whether `bytes` could be an unlocked git-annex pointer file: one line
/// pointing at `/annex/objects/...` or `.../.git/annex/objects/...`.
/// Conservative — any match keeps `filter=annex` active.
fn is_annex_pointer(bytes: &[u8]) -> bool {
    let line = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty()
        || line.len() > MAX_ANNEX_POINTER_LEN
        || line.contains(&b'\n')
        || line.contains(&0)
    {
        return false;
    }
    line.starts_with(b"/annex/objects/")
        || line
            .windows(b".git/annex/objects/".len())
            .any(|w| w == b".git/annex/objects/")
}

/// Conservative disk-file counterpart to [`is_annex_pointer`]: symlinks
/// (locked annex files), non-regular files, and unreadable paths return `true`
/// so `filter=annex` stays active and git speaks any error itself.
fn file_is_annex_pointer(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    if !meta.file_type().is_file() {
        return true;
    }
    if meta.len() > MAX_ANNEX_POINTER_FILE_BYTES {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_ANNEX_POINTER_FILE_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return true;
    }
    is_annex_pointer(&buf)
}

/// Parse `git check-attr -z filter annex.largefiles` stdout for `expected`
/// paths: each path emits two triplets (`path\0filter\0val\0` then
/// `path\0annex.largefiles\0val\0`). Returns `true` for a path only when
/// `filter == "annex"` and `annex.largefiles == "nothing"`.
fn parse_check_attr_flags(stdout: &[u8], expected: usize) -> Option<Vec<bool>> {
    if expected == 0 {
        return Some(Vec::new());
    }
    let body = stdout.strip_suffix(b"\0")?;
    let fields: Vec<&[u8]> = body.split(|b| *b == 0).collect();
    let (chunks, rest) = fields.as_chunks::<6>();
    if !rest.is_empty() || chunks.len() != expected {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    for [_, attr1, val1, _, attr2, val2] in chunks {
        if *attr1 != b"filter" || *attr2 != b"annex.largefiles" {
            return None;
        }
        out.push(*val1 == b"annex" && *val2 == b"nothing");
    }
    Some(out)
}

/// The git program a bare [`Repo::at`] handle runs, for a caller that wants to
/// name it in a diagnostic.
#[must_use]
pub fn default_program() -> &'static OsStr {
    OsStr::new(GIT)
}

#[derive(Debug, PartialEq, Eq)]
enum InheritedEnvPlan {
    IsolateForeign,
    KeepCommitting { index_file: Option<PathBuf> },
}

fn any_local_git_env_set() -> bool {
    GIT_LOCATION_ENV_VARS
        .iter()
        .chain(GIT_FOREIGN_LOCAL_ENV_VARS)
        .any(|var| std::env::var_os(var).is_some())
}

fn non_empty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn absolutize_against(path: &Path, base: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(cwd) = base {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Walk up from `start` to find the repository's `.git` directory or linked
/// `gitdir:` target, matching `git -C <start>` without spawning a child.
fn discover_git_dir(start: &Path) -> Option<PathBuf> {
    let start = canonical_or_self(start);
    let mut dir = Some(start.as_path());
    while let Some(cur) = dir {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some(canonical_or_self(&dot_git));
        }
        if dot_git.is_file() {
            let text = fs::read_to_string(&dot_git).ok()?;
            let first = text.lines().next()?;
            let raw = first.strip_prefix("gitdir:")?.trim();
            if raw.is_empty() {
                return None;
            }
            let target = Path::new(raw);
            let resolved = if target.is_absolute() {
                target.to_path_buf()
            } else {
                cur.join(target)
            };
            return Some(canonical_or_self(&resolved));
        }
        dir = cur.parent();
    }
    None
}

fn plan_inherited_git_env(
    repo_root: &Path,
    cwd: Option<&Path>,
    inherited_git_dir: Option<&OsStr>,
    inherited_index_file: Option<&OsStr>,
) -> InheritedEnvPlan {
    let Some(repo_git_dir) = discover_git_dir(repo_root) else {
        return InheritedEnvPlan::IsolateForeign;
    };
    let abs_index = inherited_index_file.map(|raw| absolutize_against(Path::new(raw), cwd));
    let caller_git_dir = match inherited_git_dir {
        Some(raw) => Some(canonical_or_self(&absolutize_against(Path::new(raw), cwd))),
        None => abs_index
            .as_deref()
            .and_then(Path::parent)
            .filter(|parent| parent.join("HEAD").is_file())
            .map(canonical_or_self)
            .or_else(|| cwd.and_then(discover_git_dir)),
    };
    let same_repo = caller_git_dir.as_deref() == Some(repo_git_dir.as_path());
    let index_under_repo = inherited_git_dir.is_none()
        && abs_index.as_deref().is_some_and(|idx| {
            idx.parent()
                .map(canonical_or_self)
                .is_some_and(|parent| parent == repo_git_dir)
        });
    if same_repo || index_under_repo {
        InheritedEnvPlan::KeepCommitting {
            index_file: abs_index,
        }
    } else {
        InheritedEnvPlan::IsolateForeign
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oid_shapes_are_sha1_or_sha256_hex() {
        assert!(is_oid(&"a".repeat(40)));
        assert!(is_oid(&"0".repeat(64)));
        assert!(!is_oid("HEAD"));
        assert!(!is_oid(&"a".repeat(39)));
        assert!(!is_oid(&"z".repeat(40)));
        assert!(!is_oid(""));
    }

    #[test]
    fn batch_check_lines_parse_present_and_missing() {
        let present = parse_batch_line("fd3959e7e0fc6795a7d18e476c6e4e4fd386d8d5 blob 5")
            .expect("parseable")
            .expect("present");
        assert_eq!(present.kind, "blob");
        assert_eq!(present.size, 5);

        assert!(
            parse_batch_line("0000000000000000000000000000000000000000 missing")
                .expect("parseable")
                .is_none()
        );
        assert!(parse_batch_line("garbage").is_err());
    }

    /// The oid guard runs BEFORE git is spawned: a ref name is refused as
    /// [`GitFail::BadOid`], never resolved. Proven with a program name that
    /// does not exist — reaching git at all would produce `Spawn` instead.
    #[test]
    fn ref_names_are_refused_before_git_is_spawned() {
        let repo = Repo::at_with_program("/nonexistent", "definitely-not-git-b7f3");
        let fail = repo.object_exists("HEAD").expect_err("HEAD is not an oid");
        assert!(
            matches!(&fail, GitFail::BadOid { oid } if oid == "HEAD"),
            "expected BadOid, got {fail:?}"
        );
    }

    /// An empty query answers without spawning anything.
    #[test]
    fn empty_object_info_query_spawns_nothing() {
        let repo = Repo::at_with_program("/nonexistent", "definitely-not-git-b7f3");
        assert_eq!(repo.object_info(&[]).expect("no spawn"), Vec::new());
    }

    #[test]
    fn annex_pointer_detection_matches_pointers_and_not_markdown() {
        assert!(is_annex_pointer(
            b"/annex/objects/SHA256E-s4--deadbeef.bin\n"
        ));
        assert!(is_annex_pointer(
            b"../../.git/annex/objects/ab/cd/SHA256E-s4--deadbeef.bin\r\n"
        ));
        assert!(!is_annex_pointer(b""));
        assert!(!is_annex_pointer(b"# Heading\n\n/annex/objects/foo\n"));
        assert!(!is_annex_pointer(b"ordinary markdown line\n"));
    }

    #[test]
    fn check_attr_flags_require_both_annex_filter_and_largefiles_nothing() {
        let stdout = b"a.md\0filter\0annex\0a.md\0annex.largefiles\0nothing\0\
                       b.bin\0filter\0annex\0b.bin\0annex.largefiles\0largerthan=1048576\0\
                       c.md\0filter\0upper\0c.md\0annex.largefiles\0nothing\0";
        assert_eq!(
            parse_check_attr_flags(stdout, 3),
            Some(vec![true, false, false])
        );
        assert_eq!(parse_check_attr_flags(b"short\0", 1), None);
    }

    #[test]
    fn annex_config_gate_requires_filter_and_rejects_overrides() {
        assert!(parse_annex_config(
            b"filter.annex.process git-annex filter-process\n"
        ));
        assert!(!parse_annex_config(b""));
        assert!(!parse_annex_config(
            b"filter.annex.clean git-annex smudge --clean -- %f\nannex.largefiles anything\n"
        ));
        assert!(!parse_annex_config(
            b"filter.annex.process git-annex filter-process\nannex.gitaddtoannex false\n"
        ));
    }

    #[test]
    fn annex_config_log_detects_largefiles_and_ignores_dotfiles() {
        assert!(!annex_config_log_overrides(
            b"1788344666s annex.dotfiles true\n"
        ));
        assert!(!annex_config_log_overrides(
            b"1788344666s annex.largefiles \n"
        ));
        assert!(annex_config_log_overrides(
            b"1788344666s annex.dotfiles true\n1788344999s annex.largefiles anything\n"
        ));
        assert!(annex_config_log_overrides(
            b"1788344999s annex.gitaddtoannex false\n"
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_pdeathsig_is_off_by_default_and_scoped_to_opt_in() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::ExitStatusExt as _;
        use std::time::{Duration, Instant};

        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                set_child_pdeathsig(false);
            }
        }
        let _reset = Reset;

        assert!(
            !child_pdeathsig_enabled(),
            "child PDEATHSIG must be off by default so resident daemon keeps posix_spawn"
        );

        let tmp =
            std::env::temp_dir().join(format!("mrd-git-pdeathsig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");
        let sleeper = tmp.join("sleep-git.sh");
        fs::write(&sleeper, "#!/bin/sh\nexec sleep 10\n").expect("write sleeper");
        fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o755)).expect("chmod");

        // Spawn `repo.command()` from a short-lived worker thread that exits
        // right away: Linux delivers `PR_SET_PDEATHSIG` (SIGTERM) when the
        // spawning thread exits. Off by default -> child stays alive past
        // 250ms; opted in -> child exits promptly via SIGTERM (15).
        let spawn_from_exiting_thread = |enabled: bool| -> Option<i32> {
            set_child_pdeathsig(enabled);
            let dir = tmp.clone();
            let prog = sleeper.clone();
            let mut child = std::thread::spawn(move || {
                let repo = Repo::at_with_program(&dir, &prog);
                let give_up = Instant::now() + Duration::from_secs(30);
                loop {
                    let mut cmd = repo.command();
                    cmd.stdout(Stdio::null()).stderr(Stdio::null());
                    match cmd.spawn() {
                        // A child another test forked while the script was
                        // open for writing holds it until that child execs.
                        Err(error)
                            if error.kind() == io::ErrorKind::ExecutableFileBusy
                                && Instant::now() < give_up =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        spawned => break spawned.expect("spawn sleeper"),
                    }
                }
            })
            .join()
            .expect("join spawner");

            let wait_ms = if enabled { 1500 } else { 250 };
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    return status.signal();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = child.kill();
            let _ = child.wait();
            None
        };

        assert_eq!(
            spawn_from_exiting_thread(false),
            None,
            "default Repo::command must NOT install PR_SET_PDEATHSIG pre_exec"
        );
        assert_eq!(
            spawn_from_exiting_thread(true),
            Some(15),
            "opted-in Repo::command must install PR_SET_PDEATHSIG=SIGTERM (15)"
        );
        assert_eq!(
            spawn_from_exiting_thread(false),
            None,
            "disabling child PDEATHSIG must stop installing PR_SET_PDEATHSIG"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plan_inherited_git_env_distinguishes_committing_worktree_nested_and_foreign() {
        let base =
            std::env::temp_dir().join(format!("mrd-git-env-plan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let main_repo = base.join("main");
        let main_git = main_repo.join(".git");
        let wt_git = main_git.join("worktrees/wt");
        let nested_ws = main_repo.join("ws");
        let wt = base.join("wt");
        let wt_nested = wt.join("ws");
        let ext = base.join("ext");
        let ext_git = ext.join(".git");
        let non_repo = base.join("plain");
        for dir in [&wt_git, &nested_ws, &wt_nested, &ext_git, &non_repo] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display()))
            .expect("write wt .git");

        let wt_idx = wt_git.join("next-index.lock");
        // Linked worktree hook: GIT_DIR points at wt_git.
        assert_eq!(
            plan_inherited_git_env(
                &wt,
                Some(&wt),
                Some(wt_git.as_os_str()),
                Some(wt_idx.as_os_str()),
            ),
            InheritedEnvPlan::KeepCommitting {
                index_file: Some(wt_idx.clone()),
            }
        );
        assert_eq!(
            plan_inherited_git_env(
                &wt_nested,
                Some(&wt),
                Some(wt_git.as_os_str()),
                Some(wt_idx.as_os_str()),
            ),
            InheritedEnvPlan::KeepCommitting {
                index_file: Some(wt_idx.clone()),
            }
        );
        // Mounted foreign root and main checkout beside the linked worktree are isolated.
        assert_eq!(
            plan_inherited_git_env(
                &ext,
                Some(&wt),
                Some(wt_git.as_os_str()),
                Some(wt_idx.as_os_str()),
            ),
            InheritedEnvPlan::IsolateForeign
        );
        assert_eq!(
            plan_inherited_git_env(
                &main_repo,
                Some(&wt),
                Some(wt_git.as_os_str()),
                Some(wt_idx.as_os_str()),
            ),
            InheritedEnvPlan::IsolateForeign
        );
        assert_eq!(
            plan_inherited_git_env(
                &non_repo,
                Some(&wt),
                Some(wt_git.as_os_str()),
                Some(wt_idx.as_os_str()),
            ),
            InheritedEnvPlan::IsolateForeign
        );

        // Main-checkout hook: GIT_DIR unset, relative GIT_INDEX_FILE=.git/index.
        assert_eq!(
            plan_inherited_git_env(
                &nested_ws,
                Some(&main_repo),
                None,
                Some(OsStr::new(".git/index")),
            ),
            InheritedEnvPlan::KeepCommitting {
                index_file: Some(main_repo.join(".git/index")),
            }
        );
        assert_eq!(
            plan_inherited_git_env(&ext, Some(&main_repo), None, Some(OsStr::new(".git/index"))),
            InheritedEnvPlan::IsolateForeign
        );

        // GIT_DIR unset with explicit GIT_INDEX_FILE inside main_git while cwd
        // lies inside a mounted foreign repo: main_git owns the index, so ext
        // must stay isolated.
        fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        let main_idx = main_git.join("index");
        assert_eq!(
            plan_inherited_git_env(&ext, Some(&ext), None, Some(main_idx.as_os_str())),
            InheritedEnvPlan::IsolateForeign
        );
        assert_eq!(
            plan_inherited_git_env(&main_repo, Some(&ext), None, Some(main_idx.as_os_str())),
            InheritedEnvPlan::KeepCommitting {
                index_file: Some(main_idx),
            }
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn index_entries_narrow_does_not_expand_directory_prefix() {
        let base = std::env::temp_dir().join(format!(
            "meridian-git-index-entries-narrow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(base.join("notes")).expect("mkdir notes");
        fs::write(base.join("notes/a.md"), "a\n").expect("write a");
        fs::write(base.join("notes/b.md"), "b\n").expect("write b");

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&base)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "notes/a.md", "notes/b.md"]);

        let repo = Repo::at(&base);
        let got = repo
            .index_entries(&["notes".to_owned()])
            .expect("index_entries");
        assert!(
            got.is_empty(),
            "narrow index_entries must not expand directory prefixes: {:?}",
            got.keys().collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_changes_any_refuses_corrupt_head_instead_of_treating_as_unborn() {
        let base = std::env::temp_dir().join(format!(
            "meridian-git-corrupt-head-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let unborn = base.join("unborn");
        let corrupt = base.join("corrupt");
        fs::create_dir_all(unborn.join("meridian")).expect("mkdir unborn");
        fs::create_dir_all(corrupt.join("meridian")).expect("mkdir corrupt");

        let run_git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        // Genuine unborn branch: only staged domain path triggers Ok(true).
        run_git(&unborn, &["init", "-q"]);
        fs::write(unborn.join("notes.md"), "a\n").expect("write notes");
        run_git(&unborn, &["add", "notes.md"]);
        let unborn_repo = Repo::at(&unborn);
        let cfg = ["meridian/domain.md".to_owned()];
        assert!(!unborn_repo.staged_changes_any(&cfg).expect("unborn false"));
        fs::write(unborn.join("meridian/domain.md"), "version: 2\n").expect("write domain");
        run_git(&unborn, &["add", "meridian/domain.md"]);
        assert!(unborn_repo.staged_changes_any(&cfg).expect("unborn true"));

        // Committed repo whose HEAD target ref becomes corrupt: must return Err(GitFail::Refused),
        // never fall back to `git ls-files` and report already-tracked meridian/domain.md as staged.
        run_git(&corrupt, &["init", "-q"]);
        run_git(&corrupt, &["config", "user.email", "test@example.com"]);
        run_git(&corrupt, &["config", "user.name", "Test"]);
        fs::write(corrupt.join("meridian/domain.md"), "version: 2\n").expect("write domain");
        run_git(&corrupt, &["add", "meridian/domain.md"]);
        run_git(&corrupt, &["commit", "-qm", "seed domain"]);
        let corrupt_repo = Repo::at(&corrupt);
        assert!(!corrupt_repo.staged_changes_any(&cfg).expect("clean head"));

        let head_ref = run_git(&corrupt, &["symbolic-ref", "HEAD"]);
        fs::write(corrupt.join(".git").join(&head_ref), "not-a-valid-oid\n")
            .expect("corrupt head ref");
        let err = corrupt_repo
            .staged_changes_any(&cfg)
            .expect_err("corrupt HEAD ref must refuse, not masquerade as unborn branch");
        assert!(
            matches!(err, GitFail::Refused { .. }),
            "expected GitFail::Refused on corrupt HEAD ref, got: {err:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
