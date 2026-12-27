//! In-memory per-generation manifest and discovery indexes held by
//! [`super::SqlStore`].
//!
//! Keeping these indexes beside the open `DuckDB` handle lets incremental
//! appends (`sync_catalog`) run in O(changed + affected) without scanning
//! `main.*` latest views (`hist.doc_latest` / `hist.base_latest`) or
//! `hist.body_text` on every append.
//!
//! Rollback invariant: `SqlStore::sync_catalog` takes the `Manifest` out of
//! `self.manifest` before mutating it and only puts it back after `COMMIT`
//! succeeds (or on a clean no-op). Any error or rollback drops the local
//! `Manifest`, leaving `self.manifest = None`, so the next sync reloads the
//! untouched committed state from the file.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use duckdb::Connection;
use duckdb::types::Value;

use crate::{
    FRONTMATTER_LINK_COL_TARGET_RAW, LINK_COL_BLOCK, LINK_COL_DEST_PATH, LINK_COL_DEST_ROOT,
    LINK_COL_DEST_ROOT_PATH, LINK_COL_EXCLUSION_PATH, LINK_COL_HEADING, LINK_COL_KIND,
    LINK_COL_TARGET_RAW, LOCK_COL_OBJECT, Rows, ViewError,
};

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DiscoveryScans {
    pub(crate) doc_manifest: usize,
    pub(crate) alias_view: usize,
    pub(crate) base_view: usize,
    pub(crate) rooted_view: usize,
    pub(crate) link_index_view: usize,
    pub(crate) base_link_view: usize,
    pub(crate) body_key_table: usize,
}

#[cfg(test)]
impl DiscoveryScans {
    pub(crate) fn total(self) -> usize {
        self.doc_manifest
            + self.alias_view
            + self.base_view
            + self.rooted_view
            + self.link_index_view
            + self.base_link_view
            + self.body_key_table
    }
}

#[cfg(test)]
thread_local! {
    static DISCOVERY_SCANS: std::cell::Cell<DiscoveryScans> =
        const { std::cell::Cell::new(DiscoveryScans {
            doc_manifest: 0,
            alias_view: 0,
            base_view: 0,
            rooted_view: 0,
            link_index_view: 0,
            base_link_view: 0,
            body_key_table: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn reset_discovery_scans() {
    DISCOVERY_SCANS.with(|s| s.set(DiscoveryScans::default()));
}

#[cfg(test)]
pub(crate) fn discovery_scans() -> DiscoveryScans {
    DISCOVERY_SCANS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn note_scan(update: impl FnOnce(&mut DiscoveryScans)) {
    DISCOVERY_SCANS.with(|cell| {
        let mut s = cell.get();
        update(&mut s);
        cell.set(s);
    });
}

/// Identity hasher for 32-byte blake3 digests: the leading 8 bytes are already
/// uniformly distributed, avoiding redundant `SipHash` work on every chunk.
#[derive(Default)]
pub(crate) struct DigestHasher(u64);

impl Hasher for DigestHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut buf = [0u8; 8];
        let n = bytes.len().min(8);
        buf[..n].copy_from_slice(&bytes[..n]);
        self.0 = u64::from_ne_bytes(buf);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type BodyKeySet = HashSet<[u8; 32], BuildHasherDefault<DigestHasher>>;

/// Decode a 64-character hex string into 32 raw bytes without allocating.
pub(crate) fn decode_hex32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(bytes[i * 2])?;
        let lo = nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

/// Load every committed `body_key` from `hist.body_text` in one streaming scan
/// (no `DISTINCT` hash table inside `DuckDB`, never touching `text`).
pub(crate) fn load_body_keys(conn: &Connection) -> Result<BodyKeySet, ViewError> {
    #[cfg(test)]
    note_scan(|s| s.body_key_table += 1);

    let mut stmt = conn.prepare("SELECT body_key FROM hist.body_text")?;
    let mut rows = stmt.query([])?;
    let mut set = BodyKeySet::default();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        if let Some(digest) = decode_hex32(&key) {
            set.insert(digest);
        }
    }
    Ok(set)
}

/// Promotion threshold from linear `Vec<u32>` to `HashSet<u32>` in a posting
/// list: keeps common 1–4 referrer buckets tiny while keeping edits to docs
/// that reference popular hub targets O(1).
const POSTING_LARGE_THRESHOLD: usize = 32;

#[derive(Debug)]
enum Posting {
    Small(Vec<u32>),
    Large(HashSet<u32>),
}

impl Default for Posting {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

impl Posting {
    fn insert(&mut self, id: u32) {
        match self {
            Self::Small(vec) => {
                if vec.contains(&id) {
                    return;
                }
                if vec.len() >= POSTING_LARGE_THRESHOLD {
                    let mut set: HashSet<u32> = vec.iter().copied().collect();
                    set.insert(id);
                    *self = Self::Large(set);
                } else {
                    vec.push(id);
                }
            }
            Self::Large(set) => {
                set.insert(id);
            }
        }
    }

    fn remove(&mut self, id: u32) {
        match self {
            Self::Small(vec) => {
                if let Some(pos) = vec.iter().position(|&x| x == id) {
                    vec.swap_remove(pos);
                }
            }
            Self::Large(set) => {
                set.remove(&id);
            }
        }
    }

    fn for_each(&self, mut f: impl FnMut(u32)) {
        match self {
            Self::Small(vec) => {
                for &id in vec {
                    f(id);
                }
            }
            Self::Large(set) => {
                for &id in set {
                    f(id);
                }
            }
        }
    }
}

/// Exact inverted index from target keys -> source document paths.
///
/// Used both for `resolution_affected` (lowercased `(key, base)` across `link`,
/// `frontmatter_link`, and `lock`) and for `base_affected` (case-exact target
/// and `exclusion_path` keys across `link`).
#[derive(Default)]
pub(crate) struct LinkTargetIndex {
    doc_paths: Vec<Option<String>>,
    path_to_id: HashMap<String, u32>,
    free_docs: Vec<u32>,
    key_to_id: HashMap<String, u32>,
    postings: Vec<Posting>,
    doc_keys: Vec<Vec<u32>>,
}

impl LinkTargetIndex {
    fn intern_doc(&mut self, path: &str) -> u32 {
        if let Some(&id) = self.path_to_id.get(path) {
            return id;
        }
        let id = if let Some(slot) = self.free_docs.pop() {
            self.doc_paths[slot as usize] = Some(path.to_owned());
            self.doc_keys[slot as usize].clear();
            slot
        } else {
            let slot = u32::try_from(self.doc_paths.len()).expect("doc count fits in u32");
            self.doc_paths.push(Some(path.to_owned()));
            self.doc_keys.push(Vec::new());
            slot
        };
        self.path_to_id.insert(path.to_owned(), id);
        id
    }

    fn intern_key(&mut self, key: &str) -> u32 {
        if let Some(&id) = self.key_to_id.get(key) {
            return id;
        }
        let id = u32::try_from(self.postings.len()).expect("key count fits in u32");
        self.postings.push(Posting::default());
        self.key_to_id.insert(key.to_owned(), id);
        id
    }

    /// Replace the exact set of target keys indexed for `path`.
    pub(crate) fn set_doc_keys(&mut self, path: &str, keys: &[String]) {
        if keys.is_empty() {
            self.remove_doc(path);
            return;
        }
        let doc_id = self.intern_doc(path);
        let mut new_ids: Vec<u32> = keys.iter().map(|k| self.intern_key(k)).collect();
        new_ids.sort_unstable();
        new_ids.dedup();

        let old_ids = &self.doc_keys[doc_id as usize];
        if *old_ids == new_ids {
            return;
        }
        let mut oi = 0usize;
        let mut ni = 0usize;
        while oi < old_ids.len() && ni < new_ids.len() {
            match old_ids[oi].cmp(&new_ids[ni]) {
                std::cmp::Ordering::Less => {
                    self.postings[old_ids[oi] as usize].remove(doc_id);
                    oi += 1;
                }
                std::cmp::Ordering::Greater => {
                    self.postings[new_ids[ni] as usize].insert(doc_id);
                    ni += 1;
                }
                std::cmp::Ordering::Equal => {
                    oi += 1;
                    ni += 1;
                }
            }
        }
        while oi < old_ids.len() {
            self.postings[old_ids[oi] as usize].remove(doc_id);
            oi += 1;
        }
        while ni < new_ids.len() {
            self.postings[new_ids[ni] as usize].insert(doc_id);
            ni += 1;
        }
        self.doc_keys[doc_id as usize] = new_ids;
    }

    /// Remove `path` from every posting list it belongs to.
    pub(crate) fn remove_doc(&mut self, path: &str) {
        let Some(doc_id) = self.path_to_id.remove(path) else {
            return;
        };
        let old_ids = std::mem::take(&mut self.doc_keys[doc_id as usize]);
        for kid in old_ids {
            self.postings[kid as usize].remove(doc_id);
        }
        self.doc_paths[doc_id as usize] = None;
        self.free_docs.push(doc_id);
    }

    /// Call `on_hit` for every source doc path referencing any key in `names`.
    pub(crate) fn lookup<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        mut on_hit: impl FnMut(&str),
    ) {
        for name in names {
            let Some(&kid) = self.key_to_id.get(name) else {
                continue;
            };
            self.postings[kid as usize].for_each(|doc_id| {
                if let Some(src) = &self.doc_paths[doc_id as usize] {
                    on_hit(src.as_str());
                }
            });
        }
    }

    /// Load the lowercased resolution target index from the committed `main`
    /// views (`link`, `frontmatter_link`, `lock`).
    pub(crate) fn load_resolution(conn: &Connection) -> Result<Self, ViewError> {
        #[cfg(test)]
        note_scan(|s| s.link_index_view += 1);

        let mut per_doc: HashMap<String, Vec<String>> = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT src_path, target_raw FROM link \
             UNION ALL SELECT src_path, target_raw FROM frontmatter_link \
             UNION ALL SELECT src_path, object FROM lock",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let src: String = row.get(0)?;
            let target: String = row.get(1)?;
            let entry = per_doc.entry(src).or_default();
            push_resolution_keys(&target, entry);
        }
        let mut index = Self::default();
        for (src, keys) in per_doc {
            index.set_doc_keys(&src, &keys);
        }
        Ok(index)
    }

    /// Load the case-exact base-exclusion target index from `main.link`.
    pub(crate) fn load_base_links(conn: &Connection) -> Result<Self, ViewError> {
        #[cfg(test)]
        note_scan(|s| s.base_link_view += 1);

        let mut per_doc: HashMap<String, Vec<String>> = HashMap::new();
        let mut stmt =
            conn.prepare("SELECT DISTINCT src_path, target_raw, exclusion_path FROM link")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let src: String = row.get(0)?;
            let target: String = row.get(1)?;
            let stamped: Option<String> = row.get(2)?;
            let entry = per_doc.entry(src).or_default();
            push_base_keys(&target, stamped.as_deref(), entry);
        }
        let mut index = Self::default();
        for (src, keys) in per_doc {
            index.set_doc_keys(&src, &keys);
        }
        Ok(index)
    }
}

pub(crate) fn push_resolution_keys(target: &str, out: &mut Vec<String>) {
    let key = target.trim().trim_end_matches(".md").to_lowercase();
    let base = key.rsplit('/').next().unwrap_or(key.as_str());
    if base != key {
        out.push(base.to_owned());
    }
    out.push(key);
}

fn push_base_keys(target: &str, exclusion_path: Option<&str>, out: &mut Vec<String>) {
    let target = target.trim();
    if !target.is_empty() {
        out.push(target.to_owned());
        if let Some(stem) = target.rsplit('/').next()
            && stem != target
        {
            out.push(stem.to_owned());
        }
    }
    if let Some(stamped) = exclusion_path {
        out.push(stamped.to_owned());
        if let Some(stem) = stamped.rsplit('/').next()
            && stem != stamped
        {
            out.push(stem.to_owned());
        }
    }
}

/// One stored rooted wikilink/embed row used to detect when a mounted root's
/// contents move its resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RootedLinkRow {
    target_raw: String,
    heading: Option<String>,
    block: Option<String>,
    stored: (Option<String>, Option<String>, Option<String>),
}

/// Witness of the exact inputs `resolve_dest` reads for a mounted root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootState {
    Unbound,
    BoundNoCorpus,
    BoundFingerprint {
        fingerprint: String,
        secondary_prefixes: Vec<String>,
    },
}

fn rooted_mount_of(row: &RootedLinkRow) -> Option<addr::MountName> {
    addr::Addr::parse(&row.target_raw)
        .ok()
        .filter(|parsed| addr::confined(parsed.path()))
        .and_then(|parsed| parsed.root().cloned())
}

fn current_root_state(
    root: &addr::MountName,
    corpus: &dyn model::catalog::NameCorpus,
    mounts: Option<&addr::MountSet>,
) -> Option<RootState> {
    if !mounts.is_some_and(|m| m.is_bound(root)) {
        return Some(RootState::Unbound);
    }
    let Some(index) = corpus.root_index(root) else {
        return Some(RootState::BoundNoCorpus);
    };
    corpus
        .root_fingerprint(root)
        .map(|fp| RootState::BoundFingerprint {
            fingerprint: fp.to_owned(),
            secondary_prefixes: index.secondary_prefixes().to_vec(),
        })
}

/// In-memory index of rooted wikilink/embed rows, grouped by target mount root
/// and paired with per-mount freshness witnesses.
#[derive(Default)]
pub(crate) struct RootedIndex {
    by_mount: BTreeMap<addr::MountName, HashMap<String, Vec<RootedLinkRow>>>,
    doc_mounts: HashMap<String, Vec<addr::MountName>>,
    unclassified: HashMap<String, Vec<RootedLinkRow>>,
    witness: HashMap<addr::MountName, RootState>,
}

impl RootedIndex {
    /// Load every rooted wikilink/embed row from the committed `main.link` view.
    pub(crate) fn load(conn: &Connection) -> Result<Self, ViewError> {
        #[cfg(test)]
        note_scan(|s| s.rooted_view += 1);

        let mut stmt = conn.prepare(
            "SELECT src_path, target_raw, heading, block, dest_path, dest_root, dest_root_path \
             FROM link WHERE kind IN ('wikilink','embed') AND contains(target_raw, ':')",
        )?;
        let mut rows = stmt.query([])?;
        let mut per_doc: HashMap<String, Vec<RootedLinkRow>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let target_raw: String = row.get(1)?;
            if !addr::head_carries_root_separator(&target_raw) {
                continue;
            }
            let src: String = row.get(0)?;
            per_doc.entry(src).or_default().push(RootedLinkRow {
                target_raw,
                heading: row.get(2)?,
                block: row.get(3)?,
                stored: (row.get(4)?, row.get(5)?, row.get(6)?),
            });
        }
        let mut index = Self::default();
        for (src, entries) in per_doc {
            index.set_doc_links(&src, entries);
        }
        Ok(index)
    }

    fn set_doc_links(&mut self, path: &str, entries: Vec<RootedLinkRow>) {
        self.remove_doc(path);
        if entries.is_empty() {
            return;
        }
        let mut mounts_for_doc: BTreeMap<addr::MountName, Vec<RootedLinkRow>> = BTreeMap::new();
        let mut other: Vec<RootedLinkRow> = Vec::new();
        for entry in entries {
            if let Some(mount) = rooted_mount_of(&entry) {
                mounts_for_doc.entry(mount).or_default().push(entry);
            } else if entry.stored != (None, None, None) {
                other.push(entry);
            }
        }
        if !other.is_empty() {
            self.unclassified.insert(path.to_owned(), other);
        }
        if !mounts_for_doc.is_empty() {
            let mut touched_mounts = Vec::with_capacity(mounts_for_doc.len());
            for (mount, list) in mounts_for_doc {
                touched_mounts.push(mount.clone());
                self.by_mount
                    .entry(mount)
                    .or_default()
                    .insert(path.to_owned(), list);
            }
            self.doc_mounts.insert(path.to_owned(), touched_mounts);
        }
    }

    pub(crate) fn remove_doc(&mut self, path: &str) {
        self.unclassified.remove(path);
        if let Some(mounts) = self.doc_mounts.remove(path) {
            for mount in mounts {
                let empty = if let Some(bucket) = self.by_mount.get_mut(&mount) {
                    bucket.remove(path);
                    bucket.is_empty()
                } else {
                    false
                };
                if empty {
                    self.by_mount.remove(&mount);
                    self.witness.remove(&mount);
                }
            }
        }
    }

    /// Return source doc paths whose rooted link resolution differs from their
    /// stored destination, along with the per-mount witnesses evaluated.
    pub(crate) fn affected(
        &self,
        docs: &dyn model::catalog::DocumentCatalog,
        corpus: &dyn model::catalog::NameCorpus,
        mounts: Option<&addr::MountSet>,
    ) -> (BTreeSet<String>, Vec<(addr::MountName, Option<RootState>)>) {
        let mut affected = BTreeSet::new();
        let mut checked = Vec::new();

        for (src, rows) in &self.unclassified {
            if affected.contains(src) || docs.revision(src).is_none() {
                continue;
            }
            if rows_moved(src, rows, docs, corpus, mounts) {
                affected.insert(src.clone());
            }
        }

        for (mount, docs_map) in &self.by_mount {
            let state = current_root_state(mount, corpus, mounts);
            if state.is_some() && self.witness.get(mount) == state.as_ref() {
                continue;
            }
            checked.push((mount.clone(), state));
            for (src, rows) in docs_map {
                if affected.contains(src) || docs.revision(src).is_none() {
                    continue;
                }
                if rows_moved(src, rows, docs, corpus, mounts) {
                    affected.insert(src.clone());
                }
            }
        }

        (affected, checked)
    }

    pub(crate) fn record_witnesses(&mut self, checked: Vec<(addr::MountName, Option<RootState>)>) {
        for (mount, state) in checked {
            match state {
                Some(state) => {
                    self.witness.insert(mount, state);
                }
                None => {
                    self.witness.remove(&mount);
                }
            }
        }
    }

    pub(crate) fn refresh_all_witnesses(
        &mut self,
        corpus: &dyn model::catalog::NameCorpus,
        mounts: Option<&addr::MountSet>,
    ) {
        self.witness.clear();
        for mount in self.by_mount.keys() {
            if let Some(state) = current_root_state(mount, corpus, mounts) {
                self.witness.insert(mount.clone(), state);
            }
        }
    }
}

fn rows_moved(
    src: &str,
    rows: &[RootedLinkRow],
    docs: &dyn model::catalog::DocumentCatalog,
    corpus: &dyn model::catalog::NameCorpus,
    mounts: Option<&addr::MountSet>,
) -> bool {
    for row in rows {
        let live = match crate::resolve_dest(
            docs.index(),
            &row.target_raw,
            row.heading.as_deref(),
            row.block.as_deref(),
            src,
            corpus,
            mounts,
        )
        .0
        {
            Some(crate::Dest::Ambient(path)) => (Some(path), None, None),
            Some(crate::Dest::Rooted { root, path }) => (None, Some(root), Some(path)),
            None => (None, None, None),
        };
        if live != row.stored {
            return true;
        }
    }
    false
}

/// Core per-doc and per-base revision + alias state at the pinned generation.
///
/// `revs` and `base_revs` track live (non-tombstoned) paths only, whereas
/// `latest_gen` and `base_latest_gen` intentionally retain tombstoned paths so
/// that a subsequent re-add supersedes the tombstone generation in
/// `hist.doc_superseded` / `hist.base_superseded`.
#[derive(Default)]
pub(crate) struct DocManifest {
    pub(crate) revs: HashMap<String, String>,
    pub(crate) latest_gen: HashMap<String, i64>,
    pub(crate) aliases: HashMap<String, BTreeSet<String>>,
    pub(crate) base_revs: BTreeMap<String, Option<String>>,
    pub(crate) base_latest_gen: HashMap<String, i64>,
}

impl DocManifest {
    pub(crate) fn load(conn: &Connection) -> Result<Self, ViewError> {
        #[cfg(test)]
        note_scan(|s| {
            s.doc_manifest += 1;
            s.alias_view += 1;
            s.base_view += 1;
        });

        let mut revs = HashMap::new();
        let mut latest_gen = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT path, gen, tombstone, file_rev FROM hist.doc_latest")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                let generation: i64 = row.get(1)?;
                let tombstone: bool = row.get(2)?;
                if !tombstone {
                    revs.insert(path.clone(), row.get::<_, String>(3)?);
                }
                latest_gen.insert(path, generation);
            }
        }

        let mut aliases: HashMap<String, BTreeSet<String>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare("SELECT path, value FROM frontmatter WHERE key IN ('alias','aliases')")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                let value: String = row.get(1)?;
                let parsed = model::parse_alias_list(&value);
                if !parsed.is_empty() {
                    aliases.entry(path).or_default().extend(parsed);
                }
            }
        }

        let mut base_revs = BTreeMap::new();
        let mut base_latest_gen = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT path, gen, COALESCE(tombstone, false), file_rev FROM hist.base_latest",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                let generation: i64 = row.get(1)?;
                let tombstone: bool = row.get(2)?;
                if !tombstone {
                    base_revs.insert(path.clone(), row.get::<_, Option<String>>(3)?);
                }
                base_latest_gen.insert(path, generation);
            }
        }

        Ok(Self {
            revs,
            latest_gen,
            aliases,
            base_revs,
            base_latest_gen,
        })
    }
}

/// The store's in-memory manifest at pin generation `generation`.
pub(crate) struct Manifest {
    pub(crate) generation: i64,
    pub(crate) secondary_prefixes: Vec<String>,
    pub(crate) rooted: RootedIndex,
    pub(crate) doc_state: Option<DocManifest>,
    pub(crate) body_keys: Option<BodyKeySet>,
    pub(crate) link_index: Option<LinkTargetIndex>,
    pub(crate) base_link_index: Option<LinkTargetIndex>,
}

impl Manifest {
    /// Fresh empty manifest for generation 0 (cold build): every core index is
    /// already initialized empty so gen-1 populates them directly from staged
    /// batches with zero discovery SQL queries.
    pub(crate) fn empty_cold() -> Self {
        Self {
            generation: 0,
            secondary_prefixes: Vec::new(),
            rooted: RootedIndex::default(),
            doc_state: Some(DocManifest::default()),
            body_keys: Some(BodyKeySet::default()),
            link_index: Some(LinkTargetIndex::default()),
            base_link_index: None,
        }
    }

    /// Minimal manifest loaded for an existing on-disk pin: loads only rooted
    /// rows and the latest committed `secondary_prefixes` (empty when the table
    /// is absent or empty, as on pre-U27 v18 or v17-migrated caches) for the
    /// no-op check; other indexes load lazily on demand.
    pub(crate) fn load_for_pin(
        conn: &Connection,
        generation: i64,
        known_secondary: Option<&[String]>,
    ) -> Result<Self, ViewError> {
        let rooted = RootedIndex::load(conn)?;
        let secondary_prefixes = match known_secondary {
            Some(sec) => sec.to_vec(),
            None => super::read_secondary_prefixes(conn)?.unwrap_or_default(),
        };
        Ok(Self {
            generation,
            secondary_prefixes,
            rooted,
            doc_state: None,
            body_keys: None,
            link_index: None,
            base_link_index: None,
        })
    }

    pub(crate) fn ensure_doc_state(
        &mut self,
        conn: &Connection,
    ) -> Result<&mut DocManifest, ViewError> {
        if self.doc_state.is_none() {
            self.doc_state = Some(DocManifest::load(conn)?);
        }
        Ok(self.doc_state.as_mut().expect("doc_state initialized"))
    }

    pub(crate) fn ensure_body_keys(
        &mut self,
        conn: &Connection,
    ) -> Result<&mut BodyKeySet, ViewError> {
        if self.body_keys.is_none() {
            self.body_keys = Some(load_body_keys(conn)?);
        }
        Ok(self.body_keys.as_mut().expect("body_keys initialized"))
    }

    pub(crate) fn ensure_link_index(
        &mut self,
        conn: &Connection,
    ) -> Result<&LinkTargetIndex, ViewError> {
        if self.link_index.is_none() {
            self.link_index = Some(LinkTargetIndex::load_resolution(conn)?);
        }
        Ok(self.link_index.as_ref().expect("link_index initialized"))
    }

    pub(crate) fn ensure_base_link_index(
        &mut self,
        conn: &Connection,
    ) -> Result<&LinkTargetIndex, ViewError> {
        if self.base_link_index.is_none() {
            self.base_link_index = Some(LinkTargetIndex::load_base_links(conn)?);
        }
        Ok(self
            .base_link_index
            .as_ref()
            .expect("base_link_index initialized"))
    }

    pub(crate) fn set_doc_aliases(&mut self, path: &str, aliases: Vec<String>) {
        if let Some(doc_state) = &mut self.doc_state {
            if aliases.is_empty() {
                doc_state.aliases.remove(path);
            } else {
                doc_state
                    .aliases
                    .insert(path.to_owned(), aliases.into_iter().collect());
            }
        }
    }

    /// Apply one flushed batch's link/rooted updates to the in-memory indexes
    /// (called after `fill_exclusions` so `exclusion_path` is already set).
    pub(crate) fn record_flushed_batch(&mut self, rows: &Rows) {
        if rows.doc.is_empty() {
            return;
        }
        let mut batch_rooted: HashMap<&str, Vec<RootedLinkRow>> = HashMap::new();
        let mut batch_res: Option<HashMap<&str, Vec<String>>> =
            self.link_index.is_some().then(HashMap::new);
        let mut batch_base: Option<HashMap<&str, Vec<String>>> =
            self.base_link_index.is_some().then(HashMap::new);

        for row in &rows.link {
            let Some(src) = opt_str_cell(&row[0]) else {
                continue;
            };
            let Some(target) = opt_str_cell(&row[LINK_COL_TARGET_RAW]) else {
                continue;
            };
            if let Some(map) = &mut batch_res {
                push_resolution_keys(target, map.entry(src).or_default());
            }
            if let Some(map) = &mut batch_base {
                let stamped = opt_str_cell(&row[LINK_COL_EXCLUSION_PATH]);
                push_base_keys(target, stamped, map.entry(src).or_default());
            }
            if matches!(
                opt_str_cell(&row[LINK_COL_KIND]),
                Some("wikilink" | "embed")
            ) && addr::head_carries_root_separator(target)
            {
                batch_rooted.entry(src).or_default().push(RootedLinkRow {
                    target_raw: target.to_owned(),
                    heading: opt_str_cell(&row[LINK_COL_HEADING]).map(str::to_owned),
                    block: opt_str_cell(&row[LINK_COL_BLOCK]).map(str::to_owned),
                    stored: (
                        opt_str_cell(&row[LINK_COL_DEST_PATH]).map(str::to_owned),
                        opt_str_cell(&row[LINK_COL_DEST_ROOT]).map(str::to_owned),
                        opt_str_cell(&row[LINK_COL_DEST_ROOT_PATH]).map(str::to_owned),
                    ),
                });
            }
        }

        if let Some(map) = &mut batch_res {
            for row in &rows.frontmatter_link {
                if let (Some(src), Some(target)) = (
                    opt_str_cell(&row[0]),
                    opt_str_cell(&row[FRONTMATTER_LINK_COL_TARGET_RAW]),
                ) {
                    push_resolution_keys(target, map.entry(src).or_default());
                }
            }
            for row in &rows.lock {
                if let (Some(src), Some(object)) =
                    (opt_str_cell(&row[0]), opt_str_cell(&row[LOCK_COL_OBJECT]))
                {
                    push_resolution_keys(object, map.entry(src).or_default());
                }
            }
        }

        for row in &rows.doc {
            let Some(path) = opt_str_cell(&row[0]) else {
                continue;
            };
            let rooted = batch_rooted.remove(path).unwrap_or_default();
            self.rooted.set_doc_links(path, rooted);
            if let (Some(index), Some(map)) = (&mut self.link_index, &mut batch_res) {
                let keys = map.remove(path).unwrap_or_default();
                index.set_doc_keys(path, &keys);
            }
            if let (Some(index), Some(map)) = (&mut self.base_link_index, &mut batch_base) {
                let keys = map.remove(path).unwrap_or_default();
                index.set_doc_keys(path, &keys);
            }
        }
    }

    /// Remove tombstoned documents from every in-memory index after `COMMIT`.
    pub(crate) fn remove_docs(&mut self, removed: &[String]) {
        for path in removed {
            if let Some(doc_state) = &mut self.doc_state {
                doc_state.revs.remove(path);
                doc_state.aliases.remove(path);
            }
            self.rooted.remove_doc(path);
            if let Some(index) = &mut self.link_index {
                index.remove_doc(path);
            }
            if let Some(index) = &mut self.base_link_index {
                index.remove_doc(path);
            }
        }
    }
}

fn opt_str_cell(value: &Value) -> Option<&str> {
    match value {
        Value::Text(s) => Some(s.as_str()),
        _ => None,
    }
}
