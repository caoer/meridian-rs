//! The §12 hash domain — which markdown files' bytes enter the merkle root.
//! A three-layer filter, applied in order:
//!
//! 1. **md-only floor** — only `*.md` files hash. `mdfs_config.yaml` is not md, so it is
//!    structurally outside its own domain.
//! 2. **default ignore, one rule** — any path with a dot-prefixed segment is ignored
//!    (`.github/README.md`, `.obsidian/**`, `.trash/**`). Zero enumeration;
//!    `.git`/lock/`.obsidian` artifacts are dissolved by construction and can never
//!    self-invalidate a guard. This floor is structural: custom `!` re-includes cannot
//!    lift it.
//! 3. **custom ignore** — `mdfs_config.yaml` carries a gitignore-style list (patterns,
//!    `!` re-includes) layered over the default. Last matching rule wins.
//!
//! The filter gates HASHING, not `load`: an ignored md file stays fully addressable —
//! `toc`/`cat`/`splice` reach it by explicit path — its bytes never enter the root (hash
//! ⊂ addressable). See [`Domain`] for the predicate and [`crate::hash_domain`] for
//! the walk that consumes it.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::listing::{Posture, scan_tree};
use crate::{IgnoredListings, Listings, WorkspaceRoot};

/// The legacy custom-ignore config file. Not markdown ⇒ never in its own
/// domain. Superseded by [`DOMAIN_CONFIG_PATH`]; still read when it is the only
/// config present, so existing workspaces keep working.
pub const CONFIG_FILE_NAME: &str = "mdfs_config.yaml";

/// The custom-ignore config, as markdown — the declaration surface a workspace
/// should use.
///
/// Markdown so the ignore list rides the frontmatter while the body carries
/// each entry's rationale.
///
/// Unlike [`CONFIG_FILE_NAME`] (non-md, structurally outside), a `.md` config
/// is inside its own hash domain, deliberately: the file that defines the
/// attested surface is itself attested, so an ignore-list change moves the root
/// instead of silently reshaping what gets checked. Bootstrap is not circular —
/// read the config, compute the domain, then hash the domain including it.
pub const DOMAIN_CONFIG_PATH: &str = model::DOMAIN_CONFIG_PATH;

/// The attested armed-set artifact (registration ruling § 4) — the one page the
/// door reads to learn a workspace's armed set, one row per armed id. Ordinary
/// in-tree markdown, inside the hash domain: the attestation IS the page, so
/// its rev matters.
///
/// Mirrors `policy::armed::ARMED_RULES_PATH` — `policy` is I/O-free and `fs`
/// knows nothing of rules, so neither crate can name the other's constant.
/// `crates/wire-serve/tests/reserved_paths.rs` holds the two spellings together.
pub const ARMED_RULES_PATH: &str = "meridian/armed-rules.md";

/// The once-armed sentinel: its presence, not its bytes, records that a
/// workspace has ever been armed. The gate needs it to tell a never-armed
/// workspace (no artifact, no marker ⇒ a no-op) from a once-armed one whose
/// artifact went missing (⇒ fail closed) — deleting the artifact is exactly the
/// attack the marker defeats.
///
/// Non-markdown on purpose: the md-only hash-domain floor keeps it out of the
/// merkle root, so writing the marker never perturbs the root a write guards.
/// Arming creates it on the first arm and never removes it; the integrity floor
/// refuses its deletion/rename at the door.
pub const ATTESTED_MARKER_PATH: &str = "meridian/attested";

/// The §12 hash-domain filter: the md-only floor + dot-segment default ignore
/// (both fixed and structural) plus the custom ignore rules and the domain
/// `version` parsed from `mdfs_config.yaml`.
///
/// `version` rides the domain config so an ignore-list change can advance the
/// merkle prefix (`b3:` → `b3a:`, §12.3); the prefix *token* is minted by
/// `model::merkle_root`, which reads [`Domain::version`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Domain {
    version: u32,
    rules: Vec<Rule>,
    secondary: Vec<String>,
}

/// WHICH §12.1 rule keeps a path out of the hash domain.
///
/// The vocabulary is the contract's own: the md-only floor, the dot-segment
/// default ignore, and the custom rules on `meridian/domain.md`. A face
/// renders [`ExclusionReason::word`]; it never spells one of these itself,
/// because a second spelling is how two faces come to name one rule
/// differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExclusionReason {
    /// The md-only floor (§12.1 rule 1): the path is not `*.md`.
    NonMarkdown,
    /// The dot-segment default ignore (§12.1 rule 2), structural — a custom
    /// `!` re-include cannot lift it.
    DotSegment,
    /// A custom ignore rule on `meridian/domain.md` (§12.1 rule 3).
    CustomIgnore,
}

impl ExclusionReason {
    /// The face-facing word. One mint, shared by every plane.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            ExclusionReason::NonMarkdown => "non-md",
            ExclusionReason::DotSegment => "dot-segment",
            ExclusionReason::CustomIgnore => "custom-ignore",
        }
    }
}

impl std::fmt::Display for ExclusionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.word())
    }
}

/// §12.1 rule 2 in ONE spelling: is `name` — a single path segment —
/// dot-prefixed?
///
/// The structural floor is also a WALK law: every enumerator that feeds a
/// serving or caveat face skips a dot-prefixed segment without entering it —
/// the hash-domain walk, the link fallback index, and the declined-markdown
/// scan all call THIS predicate. It exists because two walks once disagreed
/// about the rule (dogfood F11, 2026-08-15): `mrd rules` walked a dot-named
/// snapshot directory the record projection holds zero records for, and
/// reddened for files the engine does not serve. One spelling, and the two
/// faces cannot diverge again.
#[must_use]
pub fn dot_segment(name: &str) -> bool {
    name.starts_with('.')
}

/// WHY a wikilink target is a real file the hash domain does not carry, or
/// `None`. THE ONE MINT for the edge-map planes: the `links` doors and the
/// `sql link` projection both ask through here, so a `dot-segment` in one face
/// can never be a `custom-ignore` in the other (session decision 0034).
///
/// TWO CONDITIONS, and the first is the discriminator the column exists for:
///
/// 1. **A file must really be there.** Without the disk probe a reason would
///    attach to `[[.private/typo]]` — a path with no file behind it — and a
///    GENUINE TYPO MUST CARRY NO REASON. That is what tells an author "your
///    link is broken" apart from "this file is deliberately unhashed".
/// 2. The domain must exclude it, per [`Domain::exclusion`].
///
/// TWO ARMS answer, in order (ruling 2026-08-14, design (a-1)):
///
/// - **Literal**: the target as written plus the `.md` append rule — the
///   spelling a caller writes for a page.
/// - **Bare-name fallback**: a target with no `/` resolves by basename over
///   the out-of-domain files (an excluded file is absent from the corpus
///   index by construction, so the ambient basename search cannot answer).
///   Two guards are ratified scope, not advice: the match is **case-EXACT**
///   (an APFS case-folding probe would stamp `abc.BASE` — a genuine typo —
///   as deliberate), and an ambiguous basename takes the **deterministic
///   tie-break** shortest path then lexicographic, so nothing downstream is
///   walk-order-sensitive.
///
/// A PATHED spelling never falls back, deliberately: `git/GIT.base` written
/// where only `sources/git/GIT.base` exists is genuine rot, and a suffix walk
/// would stamp it as deliberate — erasing exactly the typo-vs-deliberate
/// discriminator. Stated limit, not a bug: a pathed spelling only a suffix
/// walk could find (e.g. `attachments/….xlsx` on the measuring corpus) stays
/// bare; the raw `link` rows remain the escape hatch for censusing those.
///
/// The out-of-domain index walks once, lazily, on the first bare-name miss —
/// dot-segment names are never walked (invisible to the vault the way the
/// app's own index treats them, and the rule that keeps `.git` unwalked), and
/// walk I/O errors read as absence, the same posture as the literal arm's
/// `is_file`.
/// Cached out-of-domain basename index for [`LinkTargetProbe`].
///
/// Exact basename → workspace-relative paths of non-dot-segment files excluded
/// by the hash domain, each list sorted by the ratified tie-break (byte length,
/// then lexicographic) so the pick is `first()` and determinism holds by
/// construction. Built once per workspace domain and patched incrementally from
/// the daemon's event feed so `sql` appends never walk the tree under the
/// `SqlStore` mutex.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackIndex {
    /// Exact basename → tie-break-sorted rel paths (shared via `Arc<str>` with
    /// `paths` so incremental patches clone references rather than path bytes).
    by_name: BTreeMap<Arc<str>, Vec<Arc<str>>>,
    /// Every indexed rel path, sorted, for O(log N + K) prefix-removal queries.
    paths: BTreeSet<Arc<str>>,
    /// Every directory listed and every entry identified during the build or
    /// patch. An incomplete index answers its own call and is never kept for
    /// reuse.
    complete: bool,
}

impl FallbackIndex {
    /// Whether every directory listed and every entry was identified cleanly.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Whether `rel` is currently present in the index (`O(log N)`).
    #[must_use]
    pub fn contains_path(&self, rel: &Path) -> bool {
        normalized_non_dot_rel(rel).is_some_and(|s| self.paths.contains(s.as_str()))
    }

    /// The indexed paths under the directory `prefix`.
    pub fn paths_under(&self, prefix: &Path) -> impl Iterator<Item = &str> {
        // `'0'` follows `'/'`, as in [`Self::patch`].
        let prefix = normalized_non_dot_rel(prefix);
        let bounds = prefix.map(|p| (format!("{p}/"), format!("{p}0")));
        bounds.into_iter().flat_map(move |(start, end)| {
            self.paths
                .range::<str, _>((
                    Bound::Included(start.as_str()),
                    Bound::Excluded(end.as_str()),
                ))
                .map(AsRef::as_ref)
        })
    }

    /// The tie-break-winning path for an exact basename, if any.
    #[must_use]
    pub fn first_for_name(&self, name: &str) -> Option<&str> {
        self.by_name
            .get(name)
            .and_then(|paths| paths.first())
            .map(AsRef::as_ref)
    }

    /// Incrementally update a complete [`FallbackIndex`] from a feed's dirty
    /// paths and removed path prefixes, under `domain`.
    ///
    /// Returns `None` when every probed path already matches `self` and every
    /// probe completed cleanly, so the caller can keep the existing
    /// `Arc<FallbackIndex>` without cloning. Returns `Some(updated)` when any
    /// entry appeared, vanished, or could not be probed (`updated.complete == false`).
    #[must_use]
    pub fn patch(
        &self,
        root: &WorkspaceRoot,
        domain: &Domain,
        dirty: &BTreeSet<PathBuf>,
        removed_prefixes: &BTreeSet<PathBuf>,
    ) -> Option<Self> {
        let mut to_check: BTreeSet<String> = BTreeSet::new();
        for rel in dirty {
            if let Some(s) = normalized_non_dot_rel(rel)
                && domain.exclusion(Path::new(&s)).is_some()
            {
                to_check.insert(s);
            }
        }
        for pref in removed_prefixes {
            let Some(pref_str) = normalized_non_dot_rel(pref) else {
                continue;
            };
            if self.paths.contains(pref_str.as_str()) {
                to_check.insert(pref_str.clone());
            }
            // In UTF-8/ASCII, `'/'` is 0x2F and `'0'` is 0x30, so every path
            // starting with `"{pref_str}/"` lies in `[start, end)`.
            let start = format!("{pref_str}/");
            let end = format!("{pref_str}0");
            for path in self.paths.range::<str, _>((
                Bound::Included(start.as_str()),
                Bound::Excluded(end.as_str()),
            )) {
                to_check.insert(path.to_string());
            }
        }
        if to_check.is_empty() {
            return None;
        }

        let mut path_cache = PathVerifyCache::default();
        let mut complete = self.complete;
        let mut to_insert: Vec<String> = Vec::new();
        let mut to_remove: Vec<String> = Vec::new();

        for path_str in to_check {
            let was_present = self.paths.contains(path_str.as_str());
            let (present, entry_complete) =
                probe_excluded_file(root, domain, &path_str, &mut path_cache);
            complete &= entry_complete;
            if present && !was_present {
                to_insert.push(path_str);
            } else if !present && was_present {
                to_remove.push(path_str);
            }
        }

        if to_insert.is_empty() && to_remove.is_empty() && complete {
            return None;
        }

        let mut next = self.clone();
        for path in to_remove {
            next.paths.remove(path.as_str());
            if let Some(name) = basename(&path)
                && let Some(list) = next.by_name.get_mut(name)
            {
                list.retain(|p| p.as_ref() != path.as_str());
                if list.is_empty() {
                    next.by_name.remove(name);
                }
            }
        }
        for path in to_insert {
            let arc: Arc<str> = Arc::from(path.as_str());
            next.paths.insert(Arc::clone(&arc));
            if let Some(name) = basename(&path) {
                let list = if let Some(list) = next.by_name.get_mut(name) {
                    list
                } else {
                    next.by_name.entry(Arc::from(name)).or_default()
                };
                if !list.iter().any(|p| p.as_ref() == path.as_str()) {
                    list.push(arc);
                    list.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                }
            }
        }
        next.complete = complete;
        Some(next)
    }
}

pub struct LinkTargetProbe<'a> {
    root: &'a WorkspaceRoot,
    domain: &'a Domain,
    /// Exact basename → out-of-domain rel paths, each list sorted by the
    /// ratified tie-break (byte length, then lexicographic) so the pick is
    /// `first()` and determinism holds by construction.
    index: OnceCell<Arc<FallbackIndex>>,
    /// Parent directory → the UTF-8 entry names [`Self::spelled_on_disk`]
    /// listed there, or `None` for a directory that could not be listed, so
    /// K probes in one directory cost one `read_dir`. A listing is taken on
    /// the first probe into its directory and answers for the probe's life,
    /// the same per-serve snapshot `index` is.
    dir_entries: RefCell<HashMap<PathBuf, Option<HashSet<String>>>>,
}

impl<'a> LinkTargetProbe<'a> {
    /// A probe over `root` under `domain`. Cheap: the fallback index is not
    /// built until a bare name misses the literal arm.
    #[must_use]
    pub fn new(root: &'a WorkspaceRoot, domain: &'a Domain) -> Self {
        LinkTargetProbe {
            root,
            domain,
            index: OnceCell::new(),
            dir_entries: RefCell::new(HashMap::new()),
        }
    }

    /// A probe over `root` under `domain` backed by an already-built fallback
    /// index. Bare-name misses consult `index` in memory and never walk the
    /// filesystem.
    #[must_use]
    pub fn with_fallback_index(
        root: &'a WorkspaceRoot,
        domain: &'a Domain,
        index: Arc<FallbackIndex>,
    ) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(index);
        LinkTargetProbe {
            root,
            domain,
            index: cell,
            dir_entries: RefCell::new(HashMap::new()),
        }
    }

    /// The §12.1 word for `target`, or `None` — [`resolution`](Self::resolution)
    /// without the path, the shape the edge-map faces render.
    #[must_use]
    pub fn exclusion(&self, target: &str) -> Option<ExclusionReason> {
        self.resolution(target).map(|(_, why)| why)
    }

    /// The full finding: the workspace-relative file `target` resolved to and
    /// WHY the domain excludes it, or `None` when no arm answers.
    #[must_use]
    pub fn resolution(&self, target: &str) -> Option<(String, ExclusionReason)> {
        let rel = Path::new(target);
        let candidate = if rel.extension().is_some() {
            rel.to_path_buf()
        } else {
            rel.with_extension("md")
        };
        if self.root.0.join(&candidate).is_file() && self.spelled_on_disk(&candidate) {
            let why = self.domain.exclusion(&candidate)?;
            return Some((candidate.to_string_lossy().into_owned(), why));
        }
        // Bare names only: a pathed spelling never falls back (see above).
        if target.contains('/') {
            return None;
        }
        let name = candidate.file_name()?.to_str()?.to_owned();
        let index = self
            .index
            .get_or_init(|| Arc::new(build_fallback_index(self.root, self.domain)));
        let path = index.first_for_name(&name)?;
        let why = self.domain.exclusion(Path::new(path))?;
        Some((path.to_owned(), why))
    }

    /// Does `candidate`'s FINAL SEGMENT match the parent directory's entry
    /// case-exactly — i.e. is this the on-disk spelling?
    ///
    /// **A stamp carries the on-disk spelling, or it does not stamp**
    /// (`base-projection.md` §5.1). `is_file` above answers `true` through
    /// filesystem case-folding on APFS, so without this the literal arm would
    /// stamp `[[bases/tasks.base]]` over on-disk `bases/TASKS.base` — a path
    /// no `base` row contains, a join key that misses — and would stamp
    /// `[[abc.base]]` over on-disk `abc.BASE` as deliberate, canonizing the
    /// exact typo the 2026-08-14 ruling's case-exact guard exists to prevent.
    /// The guard already held on the fallback arm (its candidates come from
    /// directory enumeration); this is the same guard reaching the arm it had
    /// not yet reached.
    ///
    /// A spelling that reaches bytes only through case-folding stays
    /// unverified, unstamped, and honestly dangling. An unreadable parent
    /// directory reads as absence (the standing posture), so it does not
    /// stamp either.
    fn spelled_on_disk(&self, candidate: &Path) -> bool {
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let parent = self
            .root
            .0
            .join(candidate.parent().unwrap_or(Path::new("")));
        let mut cache = self.dir_entries.borrow_mut();
        let entry = cache.entry(parent).or_insert_with_key(|dir| {
            let entries = std::fs::read_dir(dir).ok()?;
            let names: HashSet<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            Some(names)
        });
        entry.as_ref().is_some_and(|names| names.contains(name))
    }
}

/// Walk `root` for the fallback index: every non-dot-segment file the domain
/// excludes, keyed by exact basename, candidate lists in tie-break order.
/// Per-entry I/O errors skip the entry (absence posture, as `is_file`) and mark
/// the index incomplete so a caching caller will not keep a partial snapshot.
/// Build a [`FallbackIndex`] for `root` under `domain`, running to completion
/// even under an active caller watch (use [`try_build_fallback_index`] when
/// caller/stop cancellation should abort the walk).
#[must_use]
#[expect(
    clippy::missing_panics_doc,
    reason = "caller::hold() suppresses the only Err build_fallback_index_from can return"
)]
pub fn build_fallback_index(root: &WorkspaceRoot, domain: &Domain) -> FallbackIndex {
    let _hold = crate::caller::hold();
    build_fallback_index_from(root, domain, &Listings::none())
        .expect("held fallback walk cannot be cancelled")
        .0
}

/// [`build_fallback_index`], aborting with `ConnectionAborted` when the
/// thread's [`crate::caller::watch`] reports the caller left or the engine is
/// stopping.
///
/// # Errors
/// [`io::ErrorKind::ConnectionAborted`] when caller/stop cancellation ended
/// the walk before completion.
pub fn try_build_fallback_index(
    root: &WorkspaceRoot,
    domain: &Domain,
) -> io::Result<FallbackIndex> {
    build_fallback_index_from(root, domain, &Listings::none()).map(|(index, _, _)| index)
}

/// Every non-dot-segment regular file at or under `rel` that `domain` excludes
/// (matching [`build_fallback_index`]'s walk rules). Used to expand a changed
/// directory when incrementally patching a [`FallbackIndex`] for another
/// checkout.
#[must_use]
pub fn excluded_files_under(root: &WorkspaceRoot, domain: &Domain, rel: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(rel_str) = normalized_non_dot_rel(rel) else {
        return out;
    };
    let rel_clean = PathBuf::from(rel_str);
    let abs = root.0.join(&rel_clean);
    let Ok(meta) = std::fs::symlink_metadata(&abs) else {
        return out;
    };
    if meta.file_type().is_file() {
        if domain.exclusion(&rel_clean).is_some() {
            out.push(rel_clean);
        }
        return out;
    }
    if !meta.file_type().is_dir() {
        return out;
    }
    let mut stack = vec![(abs, rel_clean)];
    while let Some((dir_abs, dir_rel)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir_abs) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if dot_segment(&name) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let child_rel = dir_rel.join(&name);
            if ft.is_dir() {
                stack.push((entry.path(), child_rel));
            } else if ft.is_file() && domain.exclusion(&child_rel).is_some() {
                out.push(child_rel);
            }
        }
    }
    out
}

/// [`build_fallback_index`], listing only the directories that moved since
/// `kept` (`base-projection.md` §7). Also answers the listings of the
/// directories the md memo behind `kept` does not hold, for the next build,
/// and how many directories this one listed.
///
/// # Errors
/// [`io::ErrorKind::ConnectionAborted`] when caller/stop cancellation ended
/// the walk before completion (never returns a truncated index).
pub fn build_fallback_index_from(
    root: &WorkspaceRoot,
    domain: &Domain,
    kept: &Listings,
) -> io::Result<(FallbackIndex, IgnoredListings, u64)> {
    let phase = timing::op::phase("exclusion.walk");
    let scan = scan_tree(
        &kept.prior(),
        &root.0,
        Posture::Lenient,
        |rel_dir, entries| {
            let mut files: Vec<Arc<str>> = Vec::new();
            let mut subdirs = Vec::new();
            for entry in entries {
                // A non-UTF-8 name can never match a UTF-8 target.
                let Some(name) = entry.name.to_str().filter(|name| !dot_segment(name)) else {
                    continue;
                };
                let rel = rel_dir.join(name);
                if entry.is_dir {
                    // No pruning of custom-ignored directories: their files are
                    // exactly what this index exists to find.
                    subdirs.push(rel);
                } else if entry.is_file
                    && domain.exclusion(&rel).is_some()
                    && let Some(rel) = rel.to_str()
                {
                    files.push(Arc::from(rel));
                }
            }
            (files, subdirs)
        },
    )?;
    let mut by_name: BTreeMap<Arc<str>, Vec<Arc<str>>> = BTreeMap::new();
    let mut paths = BTreeSet::new();
    for path in scan.found.into_iter().flat_map(|(_, files)| files) {
        if let Some(name) = basename(&path) {
            let listed = Arc::clone(&path);
            if let Some(list) = by_name.get_mut(name) {
                list.push(listed);
            } else {
                by_name.insert(Arc::from(name), vec![listed]);
            }
        }
        paths.insert(path);
    }
    for list in by_name.values_mut() {
        list.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    }
    phase.stop();
    let index = FallbackIndex {
        by_name,
        paths,
        complete: scan.err.is_none(),
    };
    Ok((index, kept.beyond_memo(scan.dirs), scan.enumerated))
}

fn normalized_non_dot_rel(rel: &Path) -> Option<String> {
    let mut out = String::new();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        let seg = seg.to_str()?;
        if dot_segment(seg) {
            return None;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(seg);
    }
    (!out.is_empty()).then_some(out)
}

fn basename(path: &str) -> Option<&str> {
    path.rsplit('/').next().filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifiedFile {
    Present,
    Absent,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AncestorState {
    RealDir,
    NotRealDir,
    Unreadable,
}

/// Per-patch cache for ancestor directory verification (no intermediate
/// symlinks, and exact on-disk casing for every segment on case-folding OSes).
#[derive(Debug, Default)]
pub(crate) struct PathVerifyCache {
    ancestors: HashMap<PathBuf, AncestorState>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    dir_entries: HashMap<PathBuf, Option<HashSet<String>>>,
}

/// Verify that `rel` names a real file under `root` with no intermediate
/// directory symlinks (matching full-tree walks that use `DirEntry::file_type`)
/// and exact on-disk segment spelling on case-folding filesystems.
pub(crate) fn verify_regular_file(
    root: &WorkspaceRoot,
    rel: &Path,
    cache: &mut PathVerifyCache,
) -> VerifiedFile {
    let mut prefix = PathBuf::new();
    let segments: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if segments.is_empty() {
        return VerifiedFile::Absent;
    }

    // Verify every ancestor directory is a real directory (not a symlink) and
    // matches on-disk spelling on case-folding platforms.
    for &seg in &segments[..segments.len() - 1] {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            match check_dir_contains(&root.0.join(&prefix), seg, &mut cache.dir_entries) {
                VerifiedFile::Present => {}
                other => return other,
            }
        }
        prefix.push(seg);
        let state =
            *cache.ancestors.entry(prefix.clone()).or_insert_with(
                || match std::fs::symlink_metadata(root.0.join(&prefix)) {
                    Ok(meta) if meta.file_type().is_dir() => AncestorState::RealDir,
                    Ok(_) => AncestorState::NotRealDir,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        AncestorState::NotRealDir
                    }
                    Err(_) => AncestorState::Unreadable,
                },
            );
        match state {
            AncestorState::RealDir => {}
            AncestorState::NotRealDir => return VerifiedFile::Absent,
            AncestorState::Unreadable => return VerifiedFile::Unreadable,
        }
    }

    let abs = root.0.join(rel);
    match std::fs::symlink_metadata(&abs) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return VerifiedFile::Absent,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return VerifiedFile::Absent;
        }
        Err(_) => return VerifiedFile::Unreadable,
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let final_seg = segments[segments.len() - 1];
        return check_dir_contains(&root.0.join(&prefix), final_seg, &mut cache.dir_entries);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    VerifiedFile::Present
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn check_dir_contains(
    dir: &Path,
    name: &str,
    dir_entries: &mut HashMap<PathBuf, Option<HashSet<String>>>,
) -> VerifiedFile {
    let entry = dir_entries
        .entry(dir.to_path_buf())
        .or_insert_with_key(|d| {
            let listing = std::fs::read_dir(d).ok()?;
            let mut names = HashSet::new();
            for item in listing {
                let item = item.ok()?;
                if let Ok(s) = item.file_name().into_string() {
                    names.insert(s);
                }
            }
            Some(names)
        });
    match entry {
        None => VerifiedFile::Unreadable,
        Some(names) if names.contains(name) => VerifiedFile::Present,
        Some(_) => VerifiedFile::Absent,
    }
}

fn probe_excluded_file(
    root: &WorkspaceRoot,
    domain: &Domain,
    path_str: &str,
    cache: &mut PathVerifyCache,
) -> (bool, bool) {
    let rel = Path::new(path_str);
    if domain.exclusion(rel).is_none() {
        return (false, true);
    }
    match verify_regular_file(root, rel, cache) {
        VerifiedFile::Present => (true, true),
        VerifiedFile::Absent => (false, true),
        VerifiedFile::Unreadable => (false, false),
    }
}

impl Domain {
    /// Requested heap these rules own. The inline struct is its owner's.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let Self {
            version: _,
            rules,
            secondary,
        } = self;
        rules
            .iter()
            .fold(
                rules.capacity().saturating_mul(size_of::<Rule>()),
                |bytes, rule| {
                    let Rule {
                        negate: _,
                        anchored: _,
                        dir_only: _,
                        segs,
                    } = rule;
                    bytes.saturating_add(model::allocation::strings_bytes(segs, segs.capacity()))
                },
            )
            .saturating_add(model::allocation::strings_bytes(
                secondary,
                secondary.capacity(),
            ))
    }

    /// The default domain: md-only floor + dot-segment ignore, no custom rules,
    /// `version` 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse the domain from `mdfs_config.yaml` text.
    ///
    /// Accepted schema (deliberately minimal — no YAML dependency enters `fs`;
    /// the workspace's single YAML decision is reserved for `policy`): an
    /// optional top-level `version:` integer and an `ignore:`
    /// block sequence of gitignore-style pattern scalars, e.g.
    ///
    /// ```yaml
    /// version: 1
    /// ignore:
    ///   - "drafts/**"
    ///   - "archive/**"
    ///   - "!archive/index.md"
    /// ```
    ///
    /// Comments (`#`, honoured outside quotes) and blank lines are ignored;
    /// unknown keys are tolerated. The list may also stand in flow form on the
    /// key's own line: `ignore: ["drafts/**", "bin/"]`.
    #[must_use]
    pub fn from_config(yaml: &str) -> Self {
        let cfg = parse_config(yaml);
        Domain {
            version: cfg.version,
            rules: cfg.ignore.iter().filter_map(|p| Rule::parse(p)).collect(),
            secondary: model::parse_secondary_prefixes_yaml(yaml),
        }
    }

    /// Parse the domain from the markdown config page ([`DOMAIN_CONFIG_PATH`]).
    ///
    /// The ignore list rides the frontmatter block and takes the same schema
    /// [`from_config`](Self::from_config) accepts — the SURFACE moved, the
    /// pattern semantics did not. A page with no frontmatter yields the default
    /// domain: a config that declares nothing ignores nothing.
    #[must_use]
    pub fn from_markdown(md: &str) -> Self {
        Self::from_config(frontmatter(md).unwrap_or(""))
    }

    /// Read the workspace's domain config, or the default domain when none is
    /// present.
    ///
    /// [`DOMAIN_CONFIG_PATH`] is the surface; [`CONFIG_FILE_NAME`] is still
    /// honoured when it is the ONLY config, so existing workspaces keep
    /// working.
    ///
    /// # Errors
    /// I/O failure reading an existing config file. An absent config is not an
    /// error — it yields [`Domain::new`].
    ///
    /// Both present is an error, not a precedence rule: two live ignore lists
    /// are two answers to "what is attested here", so the ambiguity is reported
    /// rather than resolved.
    ///
    /// The ambiguity is NOT `InvalidData`: the dispatch boundary reads that
    /// kind as "a corpus file is not UTF-8" and mints `invalid_utf8`, which
    /// would tell a caller their bytes are corrupt when both configs decode
    /// perfectly. It rides the residual kind, so the wire face is
    /// `io_error{cause}` — env class either way, and the remedy still travels.
    pub fn load(root: &WorkspaceRoot) -> io::Result<Domain> {
        Ok(Scope::load(root)?.domain)
    }

    /// The domain `version` (§12.3) — 0 unless `mdfs_config.yaml` declares one.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Whether two domains carry identical custom ignore rules (ignoring `version`).
    #[must_use]
    pub fn same_rules(&self, other: &Self) -> bool {
        self.rules == other.rules
    }

    /// Whether this domain declares any custom ignore rules beyond the
    /// structural floor (`*.md`, dot-segment).
    #[must_use]
    pub fn has_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Declared secondary-place prefixes (`secondary:` in `meridian/domain.md`),
    /// each normalized with a trailing `/`, sorted and deduplicated. Candidates
    /// under any prefix here yield to candidates outside all of them during
    /// stage-1 link and pin resolution.
    #[must_use]
    pub fn secondary_prefixes(&self) -> &[String] {
        &self.secondary
    }

    /// Is `rel` — a workspace-relative path — in the HASH domain?
    ///
    /// `false` for any non-md file, any dot-segment path, or a path the custom
    /// rules ignore. A `false` here means "not hashed", never "not
    /// addressable": the ignored file is still `load`-able by explicit path.
    ///
    /// One mint with [`Domain::exclusion`]: membership is the absence of a
    /// reason, so the predicate and the reason word can never disagree about
    /// one path. Two predicates that merely agree drift the moment either is
    /// edited.
    #[must_use]
    pub fn contains(&self, rel: &Path) -> bool {
        self.exclusion(rel).is_none()
    }

    /// WHY `rel` is outside the hash domain, or `None` when it is a member.
    ///
    /// The three §12.1 rules are checked in their published order and the
    /// FIRST one that fires is the answer — the same order [`contains`] has
    /// always evaluated, so this reports the rule that actually decided.
    ///
    /// This exists because four distinct facts — the three exclusion classes
    /// and a genuine typo — collapsed to one word at every face, leaving an
    /// excluded file indistinguishable from a broken link (session decision
    /// 0034). The reason is what ends that collapse; it never changes what is
    /// hashed.
    #[must_use]
    pub fn exclusion(&self, rel: &Path) -> Option<ExclusionReason> {
        self.exclusion_inner(rel, true)
    }

    /// [`Self::exclusion`] for a file inside a directory a walk has ALREADY
    /// descended into after pruning dot-segments and [`Self::prunes_dir`] on
    /// every ancestor: skips re-evaluating `prunes_dir` over every prefix of
    /// `rel` on every file (avoids `depth × rules` work per member on large
    /// corpora).
    #[must_use]
    pub(crate) fn exclusion_in_walked_dir(&self, rel: &Path) -> Option<ExclusionReason> {
        self.exclusion_inner(rel, false)
    }

    /// [`Self::contains`] for a file inside a directory a walk has already
    /// pruned with [`Self::prunes_dir`].
    #[must_use]
    pub(crate) fn contains_in_walked_dir(&self, rel: &Path) -> bool {
        self.exclusion_in_walked_dir(rel).is_none()
    }

    /// Whether `rel` is excluded by the domain's path and ignore rules
    /// (dot-segment or custom-ignore), ignoring the `.md` extension floor.
    /// Used for non-`.md` carriers (such as `.canvas`) that share the hash
    /// domain's directory and ignore rules.
    #[must_use]
    pub fn path_exclusion(&self, rel: &Path) -> Option<ExclusionReason> {
        self.path_exclusion_inner(rel, true)
    }

    fn exclusion_inner(&self, rel: &Path, check_ancestors: bool) -> Option<ExclusionReason> {
        // 1. md-only floor.
        if !is_markdown(rel) {
            return Some(ExclusionReason::NonMarkdown);
        }
        self.path_exclusion_inner(rel, check_ancestors)
    }

    fn path_exclusion_inner(&self, rel: &Path, check_ancestors: bool) -> Option<ExclusionReason> {
        let segments: Vec<&str> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        // 2. default ignore — any dot-prefixed segment (structural floor,
        //    above custom rules: a `!` re-include cannot lift a dot path).
        if segments.iter().any(|s| dot_segment(s)) {
            return Some(ExclusionReason::DotSegment);
        }
        // 3. custom ignore — gitignore last-match-wins. First, if any proper
        //    ancestor directory is pruned by the tree walk (`prunes_dir`), the
        //    walk never descends into it, so the file cannot enter the hash
        //    domain (e.g. a slash-less directory ignore like `"drafts"`).
        if check_ancestors && !self.rules.is_empty() && segments.len() > 1 {
            for len in 1..segments.len() {
                if self.prunes_dir_segments(&segments[..len]) {
                    return Some(ExclusionReason::CustomIgnore);
                }
            }
        }
        //    `rel` names a FILE here (the hash domain is a set of files), so
        //    dir-only rules match through `matches_file`; dir-context callers
        //    (`prunes_dir`) keep the raw form.
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches_file(&segments) {
                ignored = !rule.negate;
            }
        }
        ignored.then_some(ExclusionReason::CustomIgnore)
    }

    /// Is a symlink at `rel` OUTSIDE the detection domain — skippable by the
    /// guarded walk rather than refused?
    ///
    /// The ignored-directory carve-out, extended to the link itself: when the
    /// custom rules ignore `rel` (last-match-wins, so a `!` re-include lifts
    /// the ignore for the exact path it names) and no `!` rule could
    /// re-include anything beneath it, nothing at or behind the link can
    /// reach a hash, attest or receipt surface — the same soundness argument
    /// [`prunes_dir`](Self::prunes_dir) makes for a real directory, and the
    /// dir form matters here because a symlink may BE a directory.
    ///
    /// Reserved paths are engine substrate: neither a reserved path itself
    /// nor a directory on the way to one is ever skippable, whatever the
    /// ignore list says.
    #[must_use]
    pub fn skips_symlink(&self, rel: &Path) -> bool {
        let joined = normalized(rel);
        if RESERVED_PATHS.contains(&joined.as_str()) {
            return false;
        }
        self.prunes_dir(rel)
    }

    /// May a traversal skip `rel_dir` and everything beneath it WITHOUT
    /// changing the hash domain?
    ///
    /// [`contains`](Self::contains) answers per file, so a walk that filters
    /// afterwards has already paid the `stat`; pruning declines to descend at
    /// all. It answers `true` only when both hold:
    ///
    /// 1. the directory itself is ignored by last-match-wins, so every path
    ///    beneath it inherits the ignore; and
    /// 2. no `!` rule could re-include anything beneath it — gitignore
    ///    semantics let `!archive/index.md` survive `archive/**`, and pruning
    ///    would drop it out of the domain, a wrong root rather than a slow one.
    ///
    /// Reserved paths are never pruned: they must stay reachable regardless of
    /// what the ignore list says about the directory holding them.
    #[must_use]
    pub fn prunes_dir(&self, rel_dir: &Path) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let segments: Vec<&str> = rel_dir
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        self.prunes_dir_segments(&segments)
    }

    fn prunes_dir_segments(&self, segments: &[&str]) -> bool {
        // Never prune the workspace root itself.
        if segments.is_empty() || self.rules.is_empty() {
            return false;
        }
        // Never prune a directory on the way to a reserved path.
        if RESERVED_PATHS
            .iter()
            .any(|reserved| is_prefix_of_reserved(segments, reserved))
        {
            return false;
        }
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches(segments) {
                ignored = !rule.negate;
            }
        }
        if !ignored {
            return false;
        }
        !self
            .rules
            .iter()
            .any(|rule| rule.negate && rule.could_reinclude_under(segments))
    }
}

/// The filter, as the question `model` asks — one predicate, one owner. The
/// colour plane needs it to tell *the engine did not look* from *the engine
/// looked and the file is gone* (`wire-contract.md` §12.1, verdict-plane
/// clause); `model` cannot name a filesystem, so it names this trait instead.
impl model::HashDomain for Domain {
    fn contains(&self, rel: &str) -> bool {
        Domain::contains(self, Path::new(rel))
    }

    fn secondary_prefixes(&self) -> &[String] {
        Domain::secondary_prefixes(self)
    }
}

/// The reserved-path family: every page that is engine substrate rather than
/// content, and whose parent directories must therefore stay walkable whatever
/// the ignore list says. Public so a cross-crate test can assert the family's
/// membership, not just each member's spelling.
pub const RESERVED_PATHS: &[&str] = &[ARMED_RULES_PATH, ATTESTED_MARKER_PATH];

/// Is `dir` a directory on the path to `reserved`?
fn is_prefix_of_reserved(dir: &[&str], reserved: &str) -> bool {
    let rsegs: Vec<&str> = reserved.split('/').filter(|s| !s.is_empty()).collect();
    // The reserved file's own leaf is not a directory, so a prefix must be
    // strictly shorter than the full reserved path.
    dir.len() < rsegs.len() && dir.iter().zip(rsegs.iter()).all(|(d, r)| d == r)
}

fn is_markdown(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Read a file that may legitimately not exist without waiting on a FIFO,
/// socket, or device. `None` is absence; every other I/O failure (including
/// `ENXIO` for a non-regular file) stays an error rather than degrading into
/// "no config", which would silently widen the attested surface on an
/// unreadable file.
fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match crate::read_regular_nonblock(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The frontmatter block of a markdown page: the text between a leading `---`
/// fence and the next `---` line. `None` when the page does not open with one.
fn frontmatter(md: &str) -> Option<&str> {
    let rest = md
        .strip_prefix("---\n")
        .or_else(|| md.strip_prefix("---\r\n"))?;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if content.trim_end() == "---" {
            return Some(&rest[..offset]);
        }
        offset += line.len();
    }
    None
}

/// Is `rel` the attested armed-rules artifact ([`ARMED_RULES_PATH`])? Matches on
/// normalized path segments, so a non-canonical spelling
/// (`./meridian/armed-rules.md`) cannot dodge the INDEX-integrity floor at the
/// write door — deleting the artifact must never read as disarming.
#[must_use]
pub fn is_armed_rules(rel: &Path) -> bool {
    normalized(rel) == ARMED_RULES_PATH
}

/// Is `rel` the once-armed marker ([`ATTESTED_MARKER_PATH`])? Normalized like
/// [`is_armed_rules`]. The U4.3 INDEX-integrity floor refuses its
/// deletion/rename at the write door (security F2: deleting the marker is the
/// silent-disarm attack the fail-closed design defeats).
#[must_use]
pub fn is_attested_marker(rel: &Path) -> bool {
    normalized(rel) == ATTESTED_MARKER_PATH
}

/// A path's normalized workspace-relative spelling: `Normal` segments joined by
/// `/`, dropping `.`/`..`/empty components. The single normalizer the reserved-
/// path identity checks share, so a non-canonical spelling defeats none of them.
fn normalized(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The effective scope: which config file governs the attested set, and the
/// parsed rules. The watcher's re-scope detection (§ A.9) compares two of
/// these SEMANTICALLY — a prose-only edit to `meridian/domain.md` parses to
/// the same `Domain` and re-scopes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The config file in effect: [`DOMAIN_CONFIG_PATH`], [`CONFIG_FILE_NAME`],
    /// or `None` (built-in defaults only).
    pub config: Option<&'static str>,
    /// The parsed rules that file (or the default) defines.
    pub domain: Domain,
}

impl Scope {
    /// The scope the text of a `meridian/domain.md` defines.
    #[must_use]
    pub fn markdown(text: &str) -> Scope {
        Scope {
            config: Some(DOMAIN_CONFIG_PATH),
            domain: Domain::from_markdown(text),
        }
    }

    /// The scope the text of a legacy `mdfs_config.yaml` defines.
    #[must_use]
    pub fn legacy(text: &str) -> Scope {
        Scope {
            config: Some(CONFIG_FILE_NAME),
            domain: Domain::from_config(text),
        }
    }

    /// The built-in scope: no config file.
    #[must_use]
    pub fn builtin() -> Scope {
        Scope {
            config: None,
            domain: Domain::new(),
        }
    }

    /// The effective scope of `root` — [`Domain::load`]'s dispatch with the
    /// governing config file kept beside the rules.
    ///
    /// # Errors
    /// I/O failure reading an existing config file, or both configs present
    /// (the dual-config ambiguity [`Domain::load`] documents).
    pub fn load(root: &WorkspaceRoot) -> io::Result<Scope> {
        let md = read_optional(&root.0.join(DOMAIN_CONFIG_PATH))?;
        let yaml = read_optional(&root.0.join(CONFIG_FILE_NAME))?;
        match (md, yaml) {
            (Some(_), Some(_)) => Err(io::Error::other(format!(
                "two domain configs are present: {DOMAIN_CONFIG_PATH} and {CONFIG_FILE_NAME}. \
                     They may declare different ignore lists, so which files are attested would \
                     depend on a precedence rule no reader of either file can see. \
                     Remedy: keep {DOMAIN_CONFIG_PATH} and delete {CONFIG_FILE_NAME}."
            ))),
            (Some(text), None) => Ok(Scope::markdown(&text)),
            (None, Some(text)) => Ok(Scope::legacy(&text)),
            (None, None) => Ok(Scope::builtin()),
        }
    }
}

/// One parsed gitignore-style rule. Matching operates on path *segments*.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    /// A `!`-prefixed re-include: when it matches it clears the ignore.
    negate: bool,
    /// Rooted at the workspace (leading `/` or an internal `/`); otherwise the
    /// pattern matches at any depth (basename semantics).
    anchored: bool,
    /// A trailing `/` on the pattern: the rule names a DIRECTORY (§12.1 rule 3,
    /// trailing-slash law), so [`matches_file`](Self::matches_file) binds its
    /// segments to parent directories only — never to the file's own name.
    dir_only: bool,
    /// Pattern segments; `**` matches zero or more path segments.
    segs: Vec<String>,
}

impl Rule {
    fn parse(pattern: &str) -> Option<Rule> {
        let mut p = pattern.trim();
        if p.is_empty() || p.starts_with('#') {
            return None;
        }
        let negate = p.starts_with('!');
        if negate {
            p = &p[1..];
        }
        let dir_only = p.ends_with('/');
        let body = p.trim_end_matches('/');
        let anchored = body.starts_with('/') || body.trim_start_matches('/').contains('/');
        let mut segs: Vec<String> = body
            .split('/')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if segs.is_empty() {
            return None;
        }
        // A trailing slash means "this directory and everything under it".
        if dir_only {
            segs.push("**".to_string());
        }
        Some(Rule {
            negate,
            anchored,
            dir_only,
            segs,
        })
    }

    /// Does this rule match `path` when it names a FILE?
    ///
    /// A dir-only rule binds to directories, so the file's own — final —
    /// segment is off-limits: the rule matches only through the parents.
    /// Without this split, the `**` a trailing slash compiles to matches ZERO
    /// segments and the "directory" glob lands on the file itself — how
    /// `scratch*/` once dropped the FILE `tasks/scratch-snapS-cleanup.md` out
    /// of a live hash domain (§12.1 rule 3 trailing-slash law, dogfood
    /// 2026-08-15, card record-reproject-on-put).
    fn matches_file(&self, path: &[&str]) -> bool {
        match (self.dir_only, path.split_last()) {
            (true, Some((_, parents))) => self.matches(parents),
            (true, None) => false,
            (false, _) => self.matches(path),
        }
    }

    fn matches(&self, path: &[&str]) -> bool {
        if self.anchored {
            match_segs(&self.segs, path)
        } else {
            // Unanchored: match at any depth.
            (0..=path.len()).any(|i| match_segs(&self.segs, &path[i..]))
        }
    }

    /// Could this `!` rule re-include some path strictly BENEATH `dir`?
    ///
    /// Conservative: every uncertain case answers `true` (walk it) rather than
    /// risk dropping a re-included file out of the hash domain. Two cases admit
    /// no cheap proof and are assumed reachable — an unanchored rule (basename
    /// semantics, matching at any depth) and any rule containing `**`.
    /// Otherwise the rule names a fixed-depth path, and it can only reach under
    /// `dir` when `dir` is a proper prefix of that path.
    fn could_reinclude_under(&self, dir: &[&str]) -> bool {
        if !self.anchored || self.segs.iter().any(|s| s == "**") {
            return true;
        }
        dir.len() < self.segs.len()
            && dir
                .iter()
                .zip(self.segs.iter())
                .all(|(d, p)| seg_glob(p, d))
    }
}

/// Match pattern segments against path segments, with `**` = zero-or-more.
fn match_segs(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((head, rest)) => {
            if head == "**" {
                (0..=path.len()).any(|i| match_segs(rest, &path[i..]))
            } else if let Some((ph, ptail)) = path.split_first() {
                seg_glob(head, ph) && match_segs(rest, ptail)
            } else {
                false
            }
        }
    }
}

/// Glob one segment: `*` matches any run within the segment, `?` one char.
/// Matches in place, allocating nothing: a pattern with no wildcard is a
/// string compare, an all-ASCII pair walks bytes ([`seg_glob_bytes`]), and
/// anything else walks chars ([`seg_glob_utf8`]). The three arms agree on
/// every input.
fn seg_glob(pat: &str, name: &str) -> bool {
    if !pat.contains(['*', '?']) {
        return pat == name;
    }
    if pat.is_ascii() && name.is_ascii() {
        return seg_glob_bytes(pat.as_bytes(), name.as_bytes());
    }
    seg_glob_utf8(pat, name)
}

/// [`seg_glob`] over ASCII, where one byte is one char.
fn seg_glob_bytes(pat: &[u8], name: &[u8]) -> bool {
    let (mut pi, mut ni) = (0usize, 0usize);
    // (pat index just after the last `*`, name index that `*` is anchored at).
    let mut star: Option<(usize, usize)> = None;
    while ni < name.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star = Some((pi + 1, ni));
            pi += 1;
        } else if let Some((resume_pi, anchor_ni)) = star {
            // Backtrack: let the `*` swallow one more name char.
            pi = resume_pi;
            ni = anchor_ni + 1;
            star = Some((resume_pi, anchor_ni + 1));
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

/// [`seg_glob`] by char: `pat` and `name` are the unmatched suffixes, and each
/// step drops one whole char from the front, so `?` and a backtracking `*`
/// consume a multi-byte char as one.
fn seg_glob_utf8(mut pat: &str, mut name: &str) -> bool {
    // (pattern suffix just after the last `*`, name suffix that `*` is
    // anchored at).
    let mut star: Option<(&str, &str)> = None;
    while let Some(nc) = name.chars().next() {
        if let Some(pc) = pat.chars().next() {
            if pc == '?' || pc == nc {
                pat = &pat[pc.len_utf8()..];
                name = &name[nc.len_utf8()..];
                continue;
            }
            if pc == '*' {
                pat = &pat[1..];
                star = Some((pat, name));
                continue;
            }
        }
        if let Some((resume_pat, anchor_name)) = star
            && let Some(ac) = anchor_name.chars().next()
        {
            // Backtrack: let the `*` swallow one more name char.
            let next_anchor = &anchor_name[ac.len_utf8()..];
            pat = resume_pat;
            name = next_anchor;
            star = Some((resume_pat, next_anchor));
        } else {
            return false;
        }
    }
    pat.bytes().all(|b| b == b'*')
}

struct ParsedConfig {
    version: u32,
    ignore: Vec<String>,
}

/// Hand-parse the constrained `mdfs_config.yaml` schema (§ [`Domain::from_config`]).
/// Deliberately dependency-free — the YAML crate is reserved for `policy`.
fn parse_config(yaml: &str) -> ParsedConfig {
    let mut version = 0u32;
    let mut ignore = Vec::new();
    let mut in_ignore = false;
    for raw in yaml.lines() {
        let line = strip_comment(raw);
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        if indent == 0 {
            in_ignore = false;
            if let Some(rest) = trimmed.strip_prefix("version:") {
                if let Ok(v) = unquote(rest.trim()).parse::<u32>() {
                    version = v;
                }
            } else if trimmed == "ignore:" {
                in_ignore = true;
            } else if let Some(rest) = trimmed.strip_prefix("ignore:") {
                let rest = rest.trim();
                if rest.is_empty() {
                    in_ignore = true;
                } else if let Some(items) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']'))
                {
                    ignore.extend(flow_items(items));
                }
            }
            continue;
        }
        if in_ignore && let Some(item) = trimmed.strip_prefix('-') {
            let val = unquote(item.trim());
            if !val.is_empty() {
                ignore.push(val);
            }
        }
    }
    ParsedConfig { version, ignore }
}

/// The items of a one-line flow sequence, its brackets already off: split at
/// the commas outside quotes, unquoted, empty ones dropped.
fn flow_items(items: &str) -> Vec<String> {
    let mut quote = None;
    items
        .split(|c: char| {
            match quote {
                Some(q) if c == q => quote = None,
                None if c == '"' || c == '\'' => quote = Some(c),
                _ => {}
            }
            c == ',' && quote.is_none()
        })
        .map(unquote)
        .filter(|item| !item.is_empty())
        .collect()
}

/// Return the slice of `line` before an unquoted `#`.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote = 0u8;
    for (i, &c) in bytes.iter().enumerate() {
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'#' {
            return &line[..i];
        }
    }
    line
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let bytes = s.as_bytes();
    if s.len() >= 2
        && ((bytes[0] == b'"' && bytes[s.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[s.len() - 1] == b'\''))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    // ---- §12.1 fixture bytes, verbatim from the contract §0.3 fixtures (docs/wire-contract.md) ----
    const PLAN_V0: &str = "---\ntitle: Plan\n---\n# Goals\n\nShip the contract.\n\n## Q3\n\nship by August\n\n## Q4\n\n- item one\n- see [[2026-07-18]]\n- blocked on [[roadmap]]\n";
    const RECEIPTS_V0: &str = "# Receipts \u{2014} 2026-07-18\n"; // em dash = 3-byte UTF-8
    const GH_README: &str = "# CI notes\n";

    // §12.2 merkle encoding — a test oracle only; the production merkle_root
    // lives in `model`.
    enum Node {
        File(Vec<u8>),
        Dir(BTreeMap<String, Node>),
    }

    fn insert(tree: &mut BTreeMap<String, Node>, rel: &str, data: &[u8]) {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut cur = tree;
        for seg in &parts[..parts.len() - 1] {
            let entry = cur
                .entry((*seg).to_string())
                .or_insert_with(|| Node::Dir(BTreeMap::new()));
            cur = match entry {
                Node::Dir(m) => m,
                Node::File(_) => panic!("file/dir name clash at {seg}"),
            };
        }
        cur.insert(
            parts[parts.len() - 1].to_string(),
            Node::File(data.to_vec()),
        );
    }

    fn fold(dir: &BTreeMap<String, Node>) -> [u8; 32] {
        let mut children: Vec<(String, bool, [u8; 32])> = Vec::new();
        for (name, node) in dir {
            match node {
                Node::File(data) => {
                    children.push((name.clone(), false, *blake3::hash(data).as_bytes()));
                }
                Node::Dir(m) => {
                    if !m.is_empty() {
                        children.push((name.clone(), true, fold(m)));
                    }
                }
            }
        }
        children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut enc: Vec<u8> = Vec::new();
        for (name, is_dir, h) in &children {
            let nb = name.as_bytes();
            assert!(
                nb.len() < 128,
                "single-byte varint suffices for the fixture"
            );
            enc.push(u8::try_from(nb.len()).unwrap());
            enc.extend_from_slice(nb);
            enc.push(u8::from(*is_dir));
            enc.extend_from_slice(h);
        }
        *blake3::hash(&enc).as_bytes()
    }

    fn root_of(files: &BTreeMap<&str, Vec<u8>>) -> String {
        let mut tree = BTreeMap::new();
        for (rel, data) in files {
            insert(&mut tree, rel, data);
        }
        blake3::Hash::from_bytes(fold(&tree)).to_hex().to_string()
    }

    fn fixture() -> BTreeMap<&'static str, Vec<u8>> {
        BTreeMap::from([
            ("notes/plan.md", PLAN_V0.as_bytes().to_vec()),
            ("receipts/2026-07-18.md", RECEIPTS_V0.as_bytes().to_vec()),
            (".github/README.md", GH_README.as_bytes().to_vec()),
        ])
    }

    /// Gate 1: the §12.1 counterfactual pair. A wrong ignore implementation —
    /// one that fails to drop `.github/README.md` — computes `75a61c88…` where
    /// the correct domain computes `74162a12…`; it cannot pass both.
    #[test]
    fn counterfactual_pair_12_1() {
        // fixture byte-lengths pin the transcription (contract §0.3 sizes).
        assert_eq!(PLAN_V0.len(), 136);
        assert_eq!(RECEIPTS_V0.len(), 26);
        assert_eq!(GH_README.len(), 11);

        let domain = Domain::new();
        let all = fixture();
        let correct: BTreeMap<&str, Vec<u8>> = all
            .iter()
            .filter(|(rel, _)| domain.contains(Path::new(rel)))
            .map(|(k, v)| (*k, v.clone()))
            .collect();

        // correct: `.github/` dropped by the default dot-segment rule.
        assert_eq!(
            root_of(&correct),
            "74162a12ff0b323b52be37359cf5144fcc254ecf8801958402514a763829b5e9",
        );
        // wrong: hashing all three md files (no ignore) yields the other root.
        assert_eq!(
            root_of(&all),
            "75a61c883e372102cfe7d75e94992b9be65e33fbe95956897a4cf2ea45bb8f1b",
        );
        // the ignore decision is load-bearing: the two roots differ.
        assert_ne!(root_of(&correct), root_of(&all));
        // survivors are exactly the two non-dot md files.
        let mut survivors: Vec<&&str> = correct.keys().collect();
        survivors.sort();
        assert_eq!(survivors, vec![&"notes/plan.md", &"receipts/2026-07-18.md"]);
    }

    /// Gate 3: `mdfs_config.yaml` is non-md — structurally outside its own
    /// domain; not even a bespoke `!` re-include can pull it in (md-only floor
    /// sits above custom rules).
    #[test]
    fn config_file_is_outside_its_own_domain() {
        assert!(!Domain::new().contains(Path::new("mdfs_config.yaml")));
        assert!(!Domain::new().contains(Path::new(CONFIG_FILE_NAME)));
        let d = Domain::from_config("ignore:\n  - \"!mdfs_config.yaml\"\n");
        assert!(!d.contains(Path::new("mdfs_config.yaml")));
    }

    #[test]
    fn md_only_floor() {
        let d = Domain::new();
        assert!(d.contains(Path::new("notes/plan.md")));
        assert!(!d.contains(Path::new("notes/data.json")));
        assert!(!d.contains(Path::new("image.png")));
        assert!(!d.contains(Path::new("README")));
        assert!(d.contains(Path::new("Deep/Nested/file.MD"))); // ext case-insensitive
    }

    #[test]
    fn dot_segment_default_ignore() {
        let d = Domain::new();
        assert!(!d.contains(Path::new(".github/README.md")));
        assert!(!d.contains(Path::new(".obsidian/workspace.md")));
        assert!(!d.contains(Path::new(".trash/old.md")));
        assert!(!d.contains(Path::new("notes/.hidden.md"))); // dot segment at any depth
        assert!(d.contains(Path::new("notes/visible.md")));
    }

    /// §12.3: v1 `mdfs_config.yaml` adds `drafts/**` and bumps `version`.
    #[test]
    fn custom_ignore_drafts_12_3() {
        let d = Domain::from_config("version: 1\nignore:\n  - \"drafts/**\"\n");
        assert_eq!(d.version(), 1);
        assert!(!d.contains(Path::new("drafts/tmp.md")));
        assert!(!d.contains(Path::new("drafts/deep/nested.md")));
        assert!(d.contains(Path::new("notes/plan.md")));
    }

    /// The two spellings of one list are one domain.
    #[test]
    fn a_flow_list_ignores_what_the_block_list_does() {
        let flow = Domain::from_config("ignore: [\"skip/\", 'a,b/**', bare/]  # why\n");
        let block = Domain::from_config("ignore:\n  - \"skip/\"\n  - \"a,b/**\"\n  - bare/\n");
        for (path, member) in [
            ("skip/x.md", false),
            ("a,b/x.md", false),
            ("bare/x.md", false),
            ("notes/x.md", true),
        ] {
            assert_eq!(flow.contains(Path::new(path)), member, "flow: {path}");
            assert_eq!(block.contains(Path::new(path)), member, "block: {path}");
        }
        assert!(Domain::from_config("ignore: []\n").contains(Path::new("skip/x.md")));
    }

    #[test]
    fn custom_ignore_negation_reincludes() {
        let d = Domain::from_config("ignore:\n  - \"archive/**\"\n  - \"!archive/index.md\"\n");
        assert!(!d.contains(Path::new("archive/old.md")));
        assert!(d.contains(Path::new("archive/index.md"))); // re-included by `!`
    }

    /// §12.1 rule 3, trailing-slash law: a dir-only pattern binds directories.
    /// Regression for the live defect: the sessions root's `scratch*/` rule
    /// (declared for per-seat scratch DIRECTORIES) silently dropped the FILE
    /// `tasks/scratch-snapS-cleanup.md` out of the hash domain — the sql
    /// projection census undercounted the board by one card while the
    /// named-path doors served the file (card record-reproject-on-put,
    /// 2026-08-15). `git check-ignore` rules the same pair: exit 1 on the
    /// file, exit 0 on the directory's contents.
    #[test]
    fn dir_only_pattern_never_matches_a_bare_file() {
        let d = Domain::from_config("version: 2\nignore:\n  - \"scratch*/\"\n");
        // the incident's shape: a FILE whose basename fits the pattern body.
        assert_eq!(
            d.exclusion(Path::new(
                "year=2026/month=08/15-00-mrd-next-board/tasks/scratch-snapS-cleanup.md"
            )),
            None,
        );
        assert!(d.contains(Path::new("scratch-notes.md"))); // root-level file, same law
        // directory semantics stand: files beneath a matching dir segment.
        assert_eq!(
            d.exclusion(Path::new("results/scratch-r4/venv.md")),
            Some(ExclusionReason::CustomIgnore),
        );
        assert!(!d.contains(Path::new("scratch-top/deep/nested.md")));
    }

    /// The same law, anchored: `archive/deep/` names one directory, never the
    /// sibling file `archive/deep.md`.
    #[test]
    fn anchored_dir_only_pattern_binds_the_directory_only() {
        let d = Domain::from_config("ignore:\n  - \"archive/deep/\"\n");
        assert!(d.contains(Path::new("archive/deep.md")));
        assert!(!d.contains(Path::new("archive/deep/x.md")));
    }

    /// A `!` re-include with a trailing slash follows the same law through the
    /// same loop: it lifts the ignore for the directory's contents.
    #[test]
    fn negated_dir_only_reincludes_directory_contents() {
        let d = Domain::from_config("ignore:\n  - \"vendor/\"\n  - \"!vendor/keep/\"\n");
        assert!(!d.contains(Path::new("vendor/x.md")));
        assert!(d.contains(Path::new("vendor/keep/x.md")));
    }

    /// Dir-context matching is untouched by the trailing-slash law: the
    /// directory itself, and anything beneath it, still prunes.
    #[test]
    fn dir_only_pattern_still_prunes_the_directory() {
        let d = Domain::from_config("ignore:\n  - \"scratch*/\"\n");
        assert!(d.prunes_dir(Path::new("results/scratch-r4")));
        assert!(d.prunes_dir(Path::new("results/scratch-r4/deep")));
        assert!(!d.prunes_dir(Path::new("results")));
    }

    /// `exclusion_in_walked_dir` skips the ancestor `prunes_dir` sweep (which
    /// the walk already ran before descending) while still applying the md-only
    /// floor, dot-segment rule, and file-level custom ignore rules.
    #[test]
    fn walked_dir_exclusion_skips_ancestor_prune_but_keeps_file_rules() {
        let d = Domain::from_config("ignore:\n  - \"drafts\"\n  - \"notes/skip.md\"\n");
        // Full check excludes files under the pruned directory; walked-dir
        // skips the ancestor sweep because the walk never descends into drafts.
        assert_eq!(
            d.exclusion(Path::new("drafts/page.md")),
            Some(ExclusionReason::CustomIgnore)
        );
        assert_eq!(d.exclusion_in_walked_dir(Path::new("drafts/page.md")), None);
        // Inside unpruned directories, both agree on every rule.
        for path in [
            "notes/keep.md",
            "notes/skip.md",
            "notes/.hidden.md",
            "notes/raw.txt",
        ] {
            let p = Path::new(path);
            assert_eq!(d.exclusion_in_walked_dir(p), d.exclusion(p), "{path}");
        }
    }

    #[test]
    fn secondary_prefixes_parse_and_normalize_equally_across_yaml_forms() {
        let block = Domain::from_markdown(
            "---\nversion: 2\nsecondary:\n  - \"past/\"  # older copy\n  - /archive/old\n  - past\n---\n# Domain\n",
        );
        let flow = Domain::from_markdown(
            "---\nversion: 2\nsecondary: [\"archive/old/\", 'past/'] # comment\n---\n# Domain\n",
        );
        assert_eq!(block.secondary_prefixes(), &["archive/old/", "past/"]);
        assert_eq!(flow.secondary_prefixes(), &["archive/old/", "past/"]);
        assert_eq!(block, flow);
        assert!(block.same_rules(&Domain::new()));
        assert_ne!(block, Domain::new());
    }

    #[test]
    fn config_parsing_tolerates_comments_and_blanks() {
        let yaml = "# custom ignore\n\nversion: 2   # bumped\nignore:\n  - 'drafts/**'  # scratch\n  # a comment\n  - build/\n";
        let d = Domain::from_config(yaml);
        assert_eq!(d.version(), 2);
        assert!(!d.contains(Path::new("drafts/tmp.md")));
        assert!(!d.contains(Path::new("build/out.md")));
        assert!(!d.contains(Path::new("a/build/out.md"))); // unanchored dir at depth
        assert!(d.contains(Path::new("notes/plan.md")));
    }

    /// The journal's root-exclusion carve-out is retired: `meridian/journal.md`
    /// is an ordinary in-domain page, carved out by nothing.
    #[test]
    fn retired_journal_page_is_an_ordinary_domain_member() {
        let d = Domain::new();
        assert!(d.contains(Path::new("meridian/journal.md")));
        assert!(d.contains(Path::new("meridian/notes.md")));
    }

    #[test]
    fn default_version_is_zero() {
        assert_eq!(Domain::new().version(), 0);
        assert_eq!(Domain::from_config("ignore:\n  - \"x/**\"\n").version(), 0);
        assert_eq!(Domain::from_config("ignore: []\n").version(), 0);
    }

    /// A non-ASCII pattern or name takes the char arm: `?` and a
    /// backtracking `*` consume a multi-byte char as one, never a byte of it.
    #[test]
    fn seg_glob_matches_multibyte_segments_by_char() {
        let cases = [
            ("é*", "éa", true),
            ("?b", "éb", true),
            ("*ü", "aü", true),
            ("a*", "日本", false),
            ("日*", "日本", true),
            ("*本", "日本", true),
            ("?", "日", true),
            ("??", "日", false),
            ("é?", "é", false),
            ("*éb", "éaéb", true),
            ("*éb", "éaéc", false),
            ("*.md", "日本.md", true),
            ("n?te", "nöte", true),
            // A `*` in the name matches the pattern's `*` as a literal char.
            ("é*z", "é*z", true),
            ("é*", "é", true),
            // No wildcard: a string compare.
            ("é", "é", true),
            ("é", "e", false),
        ];
        for (pat, name, want) in cases {
            assert_eq!(seg_glob(pat, name), want, "{pat:?} against {name:?}");
        }
    }

    /// The byte arm and the char arm are one algorithm: on ASCII input, where
    /// both apply, they give the same answer.
    #[test]
    fn seg_glob_byte_and_char_arms_agree_on_ascii() {
        let cases = [
            ("scratch*", "scratch-1", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXbY", false),
            ("a**b", "ab", true),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("*", "", true),
            ("?", "", false),
            ("*a", "banana", true),
            ("*an", "banana", false),
        ];
        for (pat, name, want) in cases {
            assert_eq!(
                seg_glob_bytes(pat.as_bytes(), name.as_bytes()),
                want,
                "byte arm: {pat:?} against {name:?}"
            );
            assert_eq!(
                seg_glob_utf8(pat, name),
                want,
                "char arm: {pat:?} against {name:?}"
            );
        }
    }

    /// A pipe at `meridian/domain.md` or `mdfs_config.yaml` is refused by
    /// `Scope::load` without waiting (never treated as absent, which would
    /// widen the hash domain), while a symlink to a regular config file still
    /// loads.
    #[cfg(unix)]
    #[test]
    fn a_pipe_as_the_domain_config_is_refused_not_awaited() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        for rel in [DOMAIN_CONFIG_PATH, CONFIG_FILE_NAME] {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().to_path_buf();
            std::fs::create_dir_all(ws.join("meridian")).unwrap();
            let pipe_path = ws.join(rel);
            let c = std::ffi::CString::new(pipe_path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c` is a NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
            let ws_t = ws.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(Scope::load(&WorkspaceRoot(ws_t)));
            });
            let res = rx.recv_timeout(std::time::Duration::from_secs(3));
            if res.is_err() {
                let _ = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&pipe_path);
            }
            let err = res
                .unwrap_or_else(|_| panic!("the config pipe {rel} holds Scope::load"))
                .expect_err("a config pipe must be refused, not treated as absent");
            assert_eq!(
                err.raw_os_error(),
                Some(libc::ENXIO),
                "{rel}: unexpected error: {err}"
            );
        }

        // A symlink to a regular domain config still loads.
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        let real = ws.join("real-domain.md");
        std::fs::write(&real, "---\nignore:\n  - \"scratch/**\"\n---\n# Domain\n").unwrap();
        symlink(&real, ws.join(DOMAIN_CONFIG_PATH)).unwrap();
        let scope = Scope::load(&WorkspaceRoot(ws)).expect("symlink to regular config loads");
        assert_eq!(scope.config, Some(DOMAIN_CONFIG_PATH));
        assert!(!scope.domain.contains(Path::new("scratch/a.md")));
    }

    #[test]
    fn build_fallback_index_from_aborts_on_caller_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        for i in 0..8 {
            let sub = ws.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("extra.txt"), "excluded\n").unwrap();
        }
        let root = WorkspaceRoot(ws);
        let domain = Domain::load(&root).unwrap();

        let _watch = crate::caller::watch(|| Some(crate::caller::Gone::Stopping));
        let err = build_fallback_index_from(&root, &domain, &Listings::none())
            .expect_err("cancelled build_fallback_index_from must abort instead of truncating");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);

        // Infallible `build_fallback_index` holds caller and finishes complete.
        let index = build_fallback_index(&root, &domain);
        assert!(index.complete());
        assert_eq!(index.paths.len(), 8);
    }

    #[test]
    fn domain_from_markdown_handles_crlf_and_multibyte_utf8_without_truncation_or_panic() {
        let crlf_md = "---\r\nversion: 2\r\nignore:\r\n  - \"scratch/**\"\r\n# 中文注释测试边界\r\nsecondary:\r\n  - \"agents-past/\"\r\n---\r\n# Domain\r\n";
        let domain = Domain::from_markdown(crlf_md);
        assert_eq!(domain.version(), 2);
        assert_eq!(domain.secondary_prefixes(), &["agents-past/"]);
        assert!(!domain.contains(Path::new("scratch/a.md")));
    }
}
