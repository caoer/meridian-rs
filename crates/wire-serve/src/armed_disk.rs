//! The disk edge of a workspace's armed law — the reads both armed-law hosts
//! share.
//!
//! `policy` is I/O-free by charter, so the marker probe, the artifact read, and
//! the pinned-page source live here. The write door ([`crate::gate`]) and the
//! reaction feeder ([`crate::reaction`]) pivot on the same once-armed marker.

use std::cell::RefCell;
use std::collections::BTreeMap;

use policy::armed::PageSource;

/// Whether this workspace has ever been armed — read from the marker's
/// presence, never the artifact's: deleting the artifact must not read as
/// "never armed" (silent disarm). An ambiguous stat fails closed (assume
/// armed).
#[must_use]
pub fn once_armed(root: &fs::WorkspaceRoot) -> bool {
    root.0
        .join(fs::domain::ATTESTED_MARKER_PATH)
        .try_exists()
        .unwrap_or(true)
}

/// Read the attested armed-set artifact, or `None` when it is absent.
///
/// An artifact that exists but cannot be read is not `None` — that would be a
/// silent disarm. It reads as an empty page, which the resolver refuses as
/// corrupt.
#[must_use]
pub fn read_artifact(root: &fs::WorkspaceRoot) -> Option<String> {
    match fs::read_regular_nonblock_to_string(&root.0.join(fs::domain::ARMED_RULES_PATH)) {
        Ok(page) => Some(page),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(String::new()),
    }
}

type CachedPage = Result<String, (std::io::ErrorKind, String)>;

/// The pinned pages on disk, read once each.
///
/// The cache is for correctness, not speed: verification and loading must see
/// the same bytes, or a page edited between the two calls would load a
/// declaration the rev check never approved.
pub struct DiskPages<'a> {
    root: &'a fs::WorkspaceRoot,
    seen: RefCell<BTreeMap<String, CachedPage>>,
}

impl<'a> DiskPages<'a> {
    /// A page source rooted at `root`.
    #[must_use]
    pub fn new(root: &'a fs::WorkspaceRoot) -> Self {
        Self {
            root,
            seen: RefCell::new(BTreeMap::new()),
        }
    }
}

impl PageSource for DiskPages<'_> {
    /// Page paths reach here only from a parsed artifact row, which validated them
    /// as relative, non-escaping workspace paths at intake.
    fn read(&self, page: &str) -> std::io::Result<String> {
        if let Some(held) = self.seen.borrow().get(page) {
            return match held {
                Ok(bytes) => Ok(bytes.clone()),
                Err((kind, msg)) => Err(std::io::Error::new(*kind, msg.clone())),
            };
        }
        match fs::read_regular_nonblock_to_string(&self.root.0.join(page)) {
            Ok(bytes) => {
                self.seen
                    .borrow_mut()
                    .insert(page.to_string(), Ok(bytes.clone()));
                Ok(bytes)
            }
            Err(e) => {
                self.seen
                    .borrow_mut()
                    .insert(page.to_string(), Err((e.kind(), e.to_string())));
                Err(e)
            }
        }
    }
}

/// An armed-law resolution together with the exact disk inputs it consulted
/// (once-armed marker, attested artifact bytes, and every pinned rule page
/// read). Under `.meridian/write.lock`, [`Self::matches_disk`] verifies none
/// of those inputs moved since pre-lock resolution (Round 3 row 6).
#[derive(Debug)]
pub struct ArmedLawSnapshot {
    /// Resolved armed law from the captured disk inputs.
    pub law: policy::ArmedLaw,
    ever_armed: bool,
    artifact: Option<String>,
    pages: BTreeMap<String, Result<String, std::io::ErrorKind>>,
    moved: bool,
}

impl ArmedLawSnapshot {
    /// Resolve the armed law governing `at_path` and capture its disk inputs.
    #[must_use]
    pub fn resolve_at(root: &fs::WorkspaceRoot, at_path: &str) -> Self {
        let ever_armed = once_armed(root);
        let artifact = read_artifact(root);
        let pages = DiskPages::new(root);
        let law = policy::resolve_armed_law(
            artifact.as_deref(),
            ever_armed,
            at_path,
            &pages,
            policy::CheckLimits::default(),
        );
        Self {
            law,
            ever_armed,
            artifact,
            pages: pages
                .seen
                .into_inner()
                .into_iter()
                .map(|(k, v)| (k, v.map_err(|(kind, _)| kind)))
                .collect(),
            moved: false,
        }
    }

    /// Fold another target's captured disk inputs into this snapshot so
    /// secondary member/birth gates share the same commit-lock check.
    pub fn absorb_inputs(&mut self, other: &Self) {
        if other.moved || other.ever_armed != self.ever_armed || other.artifact != self.artifact {
            self.moved = true;
            return;
        }
        for (page, bytes) in &other.pages {
            match self.pages.get(page) {
                Some(prev) if prev != bytes => {
                    self.moved = true;
                    return;
                }
                Some(_) => {}
                None => {
                    self.pages.insert(page.clone(), bytes.clone());
                }
            }
        }
    }

    /// Whether the workspace's armed-law disk inputs still match what was
    /// observed before the write flock. Call under `.meridian/write.lock` so
    /// no [`ArmSession`] can race the check.
    #[must_use]
    pub fn matches_disk(&self, root: &fs::WorkspaceRoot) -> bool {
        if self.moved {
            return false;
        }
        if once_armed(root) != self.ever_armed {
            return false;
        }
        if read_artifact(root) != self.artifact {
            return false;
        }
        for (page, expected) in &self.pages {
            let live =
                fs::read_regular_nonblock_to_string(&root.0.join(page)).map_err(|e| e.kind());
            if live != *expected {
                return false;
            }
        }
        true
    }
}

/// Resolve the armed law governing a write at `at_path`, reading the marker,
/// the artifact, and the pinned pages from disk. The one call the serve path makes.
#[must_use]
pub fn resolve_at(root: &fs::WorkspaceRoot, at_path: &str) -> policy::ArmedLaw {
    ArmedLawSnapshot::resolve_at(root, at_path).law
}

/// Shared disk-backed armed-law resolver for a multi-file batch (such as an
/// external reconcile batch in [`crate::watch`]): checks the once-armed marker,
/// reads and parses the attested artifact once, and caches each pinned rule
/// page read, verification, and rule load across every file in the batch.
pub struct ArmedBatch<'a> {
    pages: DiskPages<'a>,
    batch: policy::armed_law::ArmedLawBatch,
}

impl<'a> ArmedBatch<'a> {
    /// Prepare a batch resolver for `root`.
    #[must_use]
    pub fn new(root: &'a fs::WorkspaceRoot) -> Self {
        let ever_armed = once_armed(root);
        let artifact = ever_armed.then(|| read_artifact(root)).flatten();
        Self {
            pages: DiskPages::new(root),
            batch: policy::armed_law::ArmedLawBatch::new(
                artifact.as_deref(),
                ever_armed,
                policy::CheckLimits::default(),
            ),
        }
    }

    /// Whether the workspace has never been armed.
    #[must_use]
    pub fn never_armed(&self) -> bool {
        self.batch.never_armed()
    }

    /// Resolve the armed law governing `at_path`, reusing the shared artifact,
    /// page cache, and loaded rules.
    pub fn resolve_at(&mut self, at_path: &str) -> policy::armed_law::ResolvedLaw<'_> {
        self.batch.resolve_at(at_path, &self.pages)
    }
}

// ── the write edge: the attest path ───────────────────────────────────────────

/// The ARM act's disk session — the attest path the binding law's refusals
/// name as the legal road (`policy::binding` row 2: a direct door write to the
/// artifact is `BindingBreak`; "arm or disarm through the attest/arm path").
///
/// This edge does not ride the caller door, deliberately: the door has no
/// whole-page replace, `create` gate-refuses the artifact on a once-armed
/// workspace, and the act's own law is `policy::armed::arm`'s faults — the
/// attestation is validated BEFORE this session ever opens. What the session
/// owns is purely the disk protocol: the workspace write flock from read to
/// commit (no TOCTOU against another writer), rename-atomic byte landing, and
/// the crash order artifact-THEN-marker — a crash between the two leaves
/// artifact-without-marker, which reads as never-armed: the safe, re-runnable
/// state. The marker landing is the act's commit point. To every OTHER
/// process this is an external write, observed exactly as an editor's save —
/// the watch/resync plane already owns that class.
pub struct ArmSession {
    lock: fs::WriteLock,
}

/// What an [`ArmSession::commit`] landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmLanding {
    /// Whether THIS commit created the once-armed marker — the genesis arm
    /// (armed-plane rung 4). Permanent: the marker is never removed.
    pub first_arm: bool,
}

impl ArmSession {
    /// Open the attest path: take the workspace write flock. Refuses busy
    /// (`WouldBlock`) exactly as the door does — one lock, one writer.
    ///
    /// # Errors
    /// Any I/O failure at the lock file; `WouldBlock` when another meridian
    /// writer holds it (transient; retry).
    pub fn open(root: &fs::WorkspaceRoot) -> std::io::Result<Self> {
        Ok(Self {
            lock: fs::WriteLock::acquire(root)?,
        })
    }

    /// The artifact bytes as they stand UNDER the lock, or `None` when absent.
    /// The caller parses strictly and composes; a corrupt artifact must refuse
    /// the act before [`ArmSession::commit`] is ever reached.
    #[must_use]
    pub fn artifact(&self) -> Option<String> {
        read_artifact(self.lock.root())
    }

    /// Land the rendered artifact page and, on a never-armed workspace, the
    /// once-armed marker — artifact FIRST, then marker (the crash order the
    /// type's docs state). Consumes the session; the flock releases on return.
    ///
    /// # Errors
    /// Any I/O failure landing either half. A failure after the artifact
    /// rename and before the marker leaves the never-armed, re-runnable state.
    pub fn commit(self, page: &str) -> std::io::Result<ArmLanding> {
        let root = self.lock.root();
        let rel = std::path::Path::new(fs::domain::ARMED_RULES_PATH);
        let candidate = model::candidate_of_body(fs::domain::ARMED_RULES_PATH, page.to_string());
        if root.0.join(rel).try_exists()? {
            fs::replace_file(root, rel, &candidate)?;
        } else {
            fs::create_file(root, rel, &candidate)?;
        }

        if once_armed(root) {
            return Ok(ArmLanding { first_arm: false });
        }
        let marker = root.0.join(fs::domain::ATTESTED_MARKER_PATH);
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&marker)?;
        fs::honest_sync(&file)?;
        if let Some(parent) = marker.parent() {
            fs::honest_sync_path(parent)?;
        }
        Ok(ArmLanding { first_arm: true })
    }
}
