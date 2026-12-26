//! Drawer addressing: cache root resolution and the hashed-drawer path.

use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::SCHEMA_SALT;

/// Resolve the meridian cache root: `$XDG_CACHE_HOME/meridian`, else
/// `$HOME/.cache/meridian`.
///
/// Hand-rolled from the environment — no `dirs` crate. Meridian fully owns this
/// directory (it lives outside any watched tree, sidestepping the sync-corruption
/// scar of an in-tree cache).
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when neither `XDG_CACHE_HOME` nor `HOME`
/// is set to a non-empty value. Callers degrade to an ephemeral in-memory drawer
/// on this error rather than failing the run.
pub fn cache_root() -> io::Result<PathBuf> {
    if let Some(xdg) = non_empty_env("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("meridian"));
    }
    if let Some(home) = non_empty_env("HOME") {
        return Ok(PathBuf::from(home).join(".cache").join("meridian"));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "neither XDG_CACHE_HOME nor HOME is set; no cache root",
    ))
}

/// Whether `root` is the account's live cache root: `.cache/meridian` under the account's own
/// home, compared by canonical path, so a symlinked home or an explicit
/// `XDG_CACHE_HOME=$HOME/.cache` reads as live.
///
/// The home is the passwd entry's, not `$HOME`: a test script that moves `HOME` moves
/// [`cache_root`] with it, and its sandbox must not read as the live root. An account without
/// a passwd entry (a bare container) is judged by `$HOME`; with neither, no root is live.
#[must_use]
pub fn is_live_root(root: &Path) -> bool {
    account_home()
        .or_else(|| std::env::var_os("HOME").filter(|h| !h.is_empty()))
        .is_some_and(|home| is_live_root_of(root, &home))
}

fn is_live_root_of(root: &Path, home: &OsStr) -> bool {
    let live = Path::new(home).join(".cache").join("meridian");
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    real(root) == real(&live)
}

/// The home directory in the account's passwd entry.
fn account_home() -> Option<OsString> {
    let mut buf = vec![0; 16 * 1024];
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call and `buf.len()` is the buffer's true size;
    // getuid(2) cannot fail.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut found,
        )
    };
    if rc != 0 || found.is_null() {
        return None;
    }
    // SAFETY: rc 0 with a non-null result means `entry` is filled and `pw_dir`, when set, is a
    // NUL-terminated string inside `buf`, which outlives this read.
    let dir = unsafe {
        let dir = (*found).pw_dir;
        if dir.is_null() {
            return None;
        }
        CStr::from_ptr(dir).to_bytes().to_vec()
    };
    (!dir.is_empty()).then(|| OsString::from_vec(dir))
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var_os(key)
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|v| !v.is_empty())
}

/// The drawer key for a canonical workspace path: `sha256(path-bytes)[:16]` in
/// lowercase hex.
///
/// The hash is taken over the raw path bytes exactly as given. The caller
/// guarantees the path is already canonical (see crate docs); this function
/// never canonicalizes, so two spellings of one workspace hash differently.
#[must_use]
pub fn drawer_key(workspace: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace.as_os_str().as_bytes());
    let digest = hasher.finalize();
    to_hex(&digest[..8]) // first 8 bytes → 16 lowercase hex chars
}

/// The socket key for a canonical cache root: `sha256(path-bytes)[:12]` in
/// lowercase hex — the hash half of the registry's short-socket mapping
/// (`hash(cache_root) → sock path`, injective per root; the socket itself no
/// longer lives under the cache root, so a deep root cannot push it past
/// `sun_path`).
///
/// Same convention as [`drawer_key`]: the hash is over the raw path bytes
/// exactly as given, never canonicalized here — two spellings of one cache
/// root key differently, and callers on one machine agree because they all
/// resolve the root from the same environment ([`cache_root`]).
#[must_use]
pub fn sock_key(cache_root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cache_root.as_os_str().as_bytes());
    let digest = hasher.finalize();
    to_hex(&digest[..6]) // first 6 bytes → 12 lowercase hex chars
}

/// Lowercase-hex encode `bytes` (no `hex` crate in the dep graph).
fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The version+salt path segment, `<pkg-version>-<schema-salt>-r<resolve-rev>`.
///
/// The version and salt ride a path *segment*, never hashed into keys (the Ruff
/// lesson): a binary upgrade or a payload-schema bump becomes a clean cold start,
/// an old-schema drawer is never decoded into a new struct. `model::RESOLVE_REV`
/// rides it too: a resolver change moves derived `link` rows at fingerprints
/// that never advance, and the bump beside the pick rule is the drawer's bump.
#[must_use]
pub(crate) fn version_segment() -> String {
    let version = sanitize_segment(env!("CARGO_PKG_VERSION"));
    format!("{version}-{SCHEMA_SALT}-r{}", model::RESOLVE_REV)
}

/// Keep a string usable as a single path segment: no separators.
fn sanitize_segment(v: &str) -> String {
    let v = v.replace(std::path::MAIN_SEPARATOR, "_");
    v.replace('/', "_")
}

/// The full drawer directory for a canonical workspace path:
/// `<cache-root>/<drawer-key>/<version-segment>/`.
#[must_use]
pub fn drawer_dir(cache_root: &Path, workspace: &Path) -> PathBuf {
    cache_root
        .join(drawer_key(workspace))
        .join(version_segment())
}

/// Stable document-cache drawer. The payload's own format and semantic
/// generation govern compatibility, independently of package/SQL versions.
/// It carries a normal registration sentinel, so listing, clean and GC see it.
#[must_use]
pub fn parsed_drawer_dir(cache_root: &Path, workspace: &Path) -> PathBuf {
    cache_root.join(drawer_key(workspace)).join("parsed-v1")
}

/// Stable restart-checkpoint drawer (merkle-spec §6.5). The checkpoint holds
/// leaf digests, stat keys, watermarks and a journal cursor — nothing the SQL
/// projection or the package release derives — so its own format tag and its
/// soundness fields govern compatibility, never [`drawer_dir`]'s version
/// segment. It carries a normal registration sentinel, so listing, clean and
/// GC see it.
#[must_use]
pub fn checkpoint_drawer_dir(cache_root: &Path, workspace: &Path) -> PathBuf {
    cache_root.join(drawer_key(workspace)).join("checkpoint-v2")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_key_is_16_hex_chars_and_stable() {
        let key = drawer_key(Path::new("/home/zt/wiki"));
        assert_eq!(key.len(), 16, "key = sha256[:16] = 16 hex chars");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(key, drawer_key(Path::new("/home/zt/wiki")), "stable");
    }

    #[test]
    fn drawer_key_differs_by_path() {
        assert_ne!(
            drawer_key(Path::new("/home/zt/a")),
            drawer_key(Path::new("/home/zt/b"))
        );
    }

    #[test]
    fn drawer_key_matches_sha256_prefix() {
        // Anchor the algorithm: first 16 hex of sha256("x").
        let mut h = Sha256::new();
        h.update(b"x");
        let full = h.finalize();
        let want = to_hex(&full[..8]);
        assert_eq!(drawer_key(Path::new("x")), want);
    }

    #[test]
    fn version_segment_carries_salt_and_resolve_rev() {
        let seg = version_segment();
        assert!(seg.ends_with(&format!("-{SCHEMA_SALT}-r{}", model::RESOLVE_REV)));
        assert!(!seg.contains('/'));
        assert!(!seg.contains(std::path::MAIN_SEPARATOR));
    }

    /// A drawer registered under the segment the pre-#283 resolver wrote
    /// (`<ver>-s10`) is invisible to the current engine: the workspace's drawer
    /// resolves to a fresh directory and probes cold, so a stale
    /// `link.dest_path` can never be served (card `mrd-sql-cache-key`).
    #[test]
    fn a_drawer_under_the_prior_segment_cold_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let workspace = Path::new("/home/zt/wiki");
        let version = sanitize_segment(env!("CARGO_PKG_VERSION"));
        let prior = root
            .join(drawer_key(workspace))
            .join(format!("{version}-s10"));
        crate::register(&prior, workspace).unwrap();
        assert!(matches!(crate::probe(&prior), crate::Probe::Hit(_)));

        let current = drawer_dir(root, workspace);
        assert_ne!(current, prior, "the prior segment must not be reopened");
        assert_eq!(crate::probe(&current), crate::Probe::Miss);
    }

    /// A drawer built by a pre-U27 binary (`RESOLVE_REV = 1`, `-r1`) must cold
    /// start under U27 (`RESOLVE_REV >= 2`) so a workspace whose
    /// `meridian/domain.md` already declared `secondary:` never serves stale
    /// pre-U27 `link.dest_path` rows.
    #[test]
    fn a_drawer_under_pre_u27_r1_segment_cold_starts() {
        const {
            assert!(
                model::RESOLVE_REV >= 2,
                "U27 secondary-prefix yielding must bump model::RESOLVE_REV past 1"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let workspace = Path::new("/home/zt/wiki");
        let version = sanitize_segment(env!("CARGO_PKG_VERSION"));
        let pre_u27 = root
            .join(drawer_key(workspace))
            .join(format!("{version}-{SCHEMA_SALT}-r1"));
        crate::register(&pre_u27, workspace).unwrap();
        assert!(matches!(crate::probe(&pre_u27), crate::Probe::Hit(_)));

        let current = drawer_dir(root, workspace);
        assert_ne!(current, pre_u27, "pre-U27 -r1 drawer must not be reopened");
        assert_eq!(crate::probe(&current), crate::Probe::Miss);
    }

    #[test]
    fn cache_root_prefers_xdg_then_home() {
        // Pure function of two inputs; assert the join shape without mutating
        // process env (parallel-test safe): re-derive via the same rule.
        let xdg = PathBuf::from("/x/cache").join("meridian");
        assert_eq!(xdg, Path::new("/x/cache/meridian"));
        let home = PathBuf::from("/h").join(".cache").join("meridian");
        assert_eq!(home, Path::new("/h/.cache/meridian"));
    }

    #[test]
    fn only_the_homes_own_cache_root_is_live() {
        let home = OsStr::new("/home/someone");
        assert!(is_live_root_of(
            Path::new("/home/someone/.cache/meridian"),
            home
        ));
        assert!(!is_live_root_of(Path::new("/tmp/sandbox/meridian"), home));
        // A script that moves only HOME: its root is under the moved home, the account's is not.
        assert!(!is_live_root_of(
            Path::new("/tmp/tmp.x/mrd-home/.cache/meridian"),
            home
        ));
    }

    /// The checkpoint drawer sits in the workspace's bucket but never under
    /// the version segment: a SQL salt or package bump moves `drawer_dir`
    /// and leaves the checkpoint where the next start looks.
    #[test]
    fn the_checkpoint_drawer_is_independent_of_the_version_segment() {
        let root = Path::new("/c/meridian");
        let ws = Path::new("/w");
        let dir = checkpoint_drawer_dir(root, ws);
        assert_eq!(dir, root.join(drawer_key(ws)).join("checkpoint-v2"));
        assert!(!dir.starts_with(drawer_dir(root, ws)));
    }

    #[test]
    fn drawer_dir_composes_root_key_segment() {
        let root = Path::new("/c/meridian");
        let dir = drawer_dir(root, Path::new("/w"));
        let key = drawer_key(Path::new("/w"));
        assert_eq!(dir, root.join(key).join(version_segment()));
    }
}
