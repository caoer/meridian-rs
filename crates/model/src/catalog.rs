//! Immutable generation metadata and fallible, pinned body access (merkle §6.8).
//! The host supplies storage and admission; model owns neither I/O nor a cache.

use crate::{
    AmbientDisk, CorpusIndex, Docs, Document, HashDomain, Node, NodeKind, NodeRev, RootedCorpus,
};
use addr::MountName;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    io,
    sync::OnceLock,
};

/// A body remains valid while this lease is alive. Consumers borrow the
/// document; escaping clones require the host's own accounting lease.
pub trait DocumentLease: Debug {
    /// Borrow the exact retained document.
    ///
    /// # Errors
    /// The retained bytes cannot be represented as a parsed document.
    fn document(&self) -> io::Result<&Document>;
}

/// One complete, immutable parsed generation. Cold members remain present in
/// metadata. Revisions, names and pin results must describe the same version
/// for the entire catalog lifetime; a failed load never changes membership.
pub trait DocumentCatalog: Debug {
    /// Every member exactly once, without hydrating bodies.
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &NodeRev)> + '_>;
    /// A known member's revision, without hydrating it.
    fn revision(&self, path: &str) -> Option<&NodeRev>;
    /// The complete name/alias index, independent of body residency.
    fn index(&self) -> &CorpusIndex;
    /// Declared normalized `secondary:` prefixes for this generation.
    ///
    /// Read before the no-op check in `SqlStore::sync_catalog_at`; catalogs
    /// that build [`CorpusIndex`] lazily override this so an unchanged sync
    /// does not construct the name index.
    fn secondary_prefixes(&self) -> Cow<'_, [String]> {
        Cow::Borrowed(self.index().secondary_prefixes())
    }
    /// Every mount root the members' wikilink and embed targets address: the
    /// union of each member's [`link_roots`], a descriptor fact fixed when
    /// that member was parsed. Answering pins no body, so a cold or
    /// unreadable member still contributes its roots.
    fn link_roots(&self) -> BTreeSet<MountName>;
    /// Pin one exact member version for a scan. `None` means absent membership
    /// only; pinning need not promote the host's read recency.
    ///
    /// # Errors
    /// Required backing, identity, parsing or admission failed. Never retry
    /// against a newer generation or silently omit a known member.
    fn pin(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>>;

    /// Pin one exact member for an interactive read. A host with read-recency
    /// accounting overrides this to promote the selected member; eager
    /// adapters can use the default borrowing pin.
    ///
    /// # Errors
    /// As [`Self::pin`]; this never selects a newer generation.
    fn pin_read(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        self.pin(path)
    }

    /// The corpus content fingerprint this catalog was built at, when known.
    fn fingerprint(&self) -> Option<&str> {
        None
    }

    /// Workspace-relative paths that may have been added, changed, or removed
    /// since `since_fingerprint`. Returning `Some(paths)` guarantees that
    /// every path outside `paths` has the exact same membership and `NodeRev`
    /// as in the generation stamped `since_fingerprint`. Returning `None`
    /// tells the caller to diff against [`Self::revisions`].
    fn changed_paths_since(&self, _since_fingerprint: &str) -> Option<Vec<&str>> {
        None
    }
}

/// A known member whose selected version could not be served.
#[derive(Debug)]
pub struct MemberFault {
    /// The member, as the catalog spells it.
    pub path: String,
    /// Why its retained version is unavailable.
    pub cause: io::Error,
}
impl std::fmt::Display for MemberFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot read retained member {}: {}",
            self.path, self.cause
        )
    }
}
impl std::error::Error for MemberFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}
impl MemberFault {
    /// Whether the same request may succeed against the same version.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        is_transient(&self.cause)
    }
}

/// The host's admission refused this lease for now (merkle §6.4): the member
/// version is intact and the same request may succeed. Carried as the payload
/// of the lease's I/O error, so every consumer that keeps the error keeps the
/// class.
#[derive(Debug)]
struct Transient(String);
impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Transient {}

/// A lease refusal a retry of the same request may clear.
#[must_use]
pub fn transient(reason: impl std::fmt::Display) -> io::Error {
    io::Error::other(Transient(reason.to_string()))
}

/// Whether a lease error is [`transient`]. Every other lease error is a
/// backing, identity or parse failure of that member version.
#[must_use]
pub fn is_transient(error: &io::Error) -> bool {
    matches!(error.get_ref(), Some(cause) if cause.is::<Transient>())
}

/// Compute over one member under a scan pin; the lease ends before this
/// returns, so a caller streaming a corpus holds one body at a time.
/// `Ok(None)` means `path` is not a member, and nothing else.
///
/// # Errors
/// A known member has no lease, cannot be pinned or borrowed, or parses to a
/// revision other than its descriptor's.
pub fn scan<T>(
    catalog: &dyn DocumentCatalog,
    path: &str,
    read: impl FnOnce(&Document) -> T,
) -> Result<Option<T>, MemberFault> {
    leased(catalog, path, false, read)
}

/// [`scan`] under an interactive lease ([`DocumentCatalog::pin_read`]): the
/// caller is serving this one member, so the host may promote its recency.
///
/// # Errors
/// As [`scan`].
pub fn read<T>(
    catalog: &dyn DocumentCatalog,
    path: &str,
    read: impl FnOnce(&Document) -> T,
) -> Result<Option<T>, MemberFault> {
    leased(catalog, path, true, read)
}

fn leased<T>(
    catalog: &dyn DocumentCatalog,
    path: &str,
    interactive: bool,
    read: impl FnOnce(&Document) -> T,
) -> Result<Option<T>, MemberFault> {
    let Some(revision) = catalog.revision(path) else {
        return Ok(None);
    };
    let fault = |cause| MemberFault {
        path: path.to_owned(),
        cause,
    };
    let lease = if interactive {
        catalog.pin_read(path)
    } else {
        catalog.pin(path)
    };
    let lease = lease
        .map_err(fault)?
        .ok_or_else(|| fault(io::Error::other("known member has no body lease")))?;
    let doc = lease.document().map_err(fault)?;
    if doc.root.node_rev != *revision {
        return Err(fault(io::Error::new(
            io::ErrorKind::InvalidData,
            "body does not match the selected revision",
        )));
    }
    Ok(Some(read(doc)))
}

/// Every mount root one document's wikilink and embed targets address. The
/// root name is read from [`addr::Addr::parse`] of each target, the grammar
/// the resolver peels; a target outside the grammar contributes no root.
#[must_use]
pub fn link_roots(doc: &Document) -> BTreeSet<MountName> {
    fn collect(node: &Node, roots: &mut BTreeSet<MountName>) {
        if let NodeKind::Wikilink { target, .. } | NodeKind::Embed { target, .. } = &node.kind
            && let Ok(addr) = addr::Addr::parse(target)
            && let Some(root) = addr.root()
        {
            roots.insert(root.clone());
        }
        for child in &node.children {
            collect(child, roots);
        }
    }
    let mut roots = BTreeSet::new();
    collect(&doc.root, &mut roots);
    roots
}

/// Inline 128-bit Bloom filter over a document's ambient referrer keys (body
/// wikilinks/embeds, keyed frontmatter wikilinks, and — when populated through
/// `query::ambient_referrer_bloom` — ambient `meridian-lock` pin targets). Zero
/// heap allocations; 0% false negatives against
/// [`crate::CorpusIndex::resolve_linkpath`], used by the `remove` door to prune
/// non-referring slots without hydrating cold bodies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkBloom(u128);

impl LinkBloom {
    /// Three-bit probe mask for one normalized stage-1 key (lowercased stem or
    /// alias).
    #[must_use]
    pub fn mask_for_key(key: &str) -> u128 {
        // FNV-1a 64-bit mixed through splitmix64 to derive three independent
        // 7-bit positions across 128 bits.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in key.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let mix = |mut x: u64| -> u32 {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            u32::try_from((x ^ (x >> 31)) & 0x7f).unwrap_or(0)
        };
        let b1 = mix(h);
        let b2 = mix(h.wrapping_add(0x9e37_79b9_7f4a_7c15));
        let b3 = mix(h.wrapping_add(0x3c6e_f372_fe94_f82a));
        (1u128 << b1) | (1u128 << b2) | (1u128 << b3)
    }

    /// Record one normalized stage-1 key in this filter.
    pub fn insert_key(&mut self, key: &str) {
        self.0 |= Self::mask_for_key(key);
    }

    /// Record one ambient linkpath target (skipping empty and rooted `root:`
    /// spellings): inserts both the normalized full key (`link_key`) and, when
    /// distinct, its trailing basename (`base`).
    pub fn insert_linkpath(&mut self, target: &str) {
        if target.is_empty() || addr::head_carries_root_separator(target) {
            return;
        }
        let key = crate::link_key(target);
        let base = key.rsplit('/').next().unwrap_or(key.as_str());
        self.insert_key(&key);
        if base != key {
            self.insert_key(base);
        }
    }

    /// Whether any probe mask in `masks` may be present in this filter.
    #[must_use]
    pub fn might_contain_any(self, masks: &[u128]) -> bool {
        if self.0 == 0 {
            return false;
        }
        for &m in masks {
            if (self.0 & m) == m {
                return true;
            }
        }
        false
    }

    /// Deduplicated probe masks for a set of already-normalized stage-1 keys.
    #[must_use]
    pub fn masks_for_keys<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<u128> {
        let mut masks = Vec::new();
        for key in keys {
            let mask = Self::mask_for_key(key);
            if !masks.contains(&mask) {
                masks.push(mask);
            }
        }
        masks
    }
}

/// Whether workspace-relative `rel_path` matches a slash-bearing normalized
/// link key `key` under [`CorpusIndex::candidates`]'s whole-segment qualified
/// path rule (e.g., `area/page.md` or `sub/area/page.md` matches `area/page`).
#[must_use]
pub fn path_matches_qualified_key(rel_path: &str, key: &str) -> bool {
    if !key.contains('/') {
        return false;
    }
    let qualified = format!("{key}.md");
    crate::matches_qualified_path(rel_path, &qualified)
}

/// Build the inline [`LinkBloom`] for one parsed document's link and
/// frontmatter planes (body wikilinks/embeds and keyed frontmatter wikilinks).
/// Callers needing full referrer coverage including `meridian-lock` pins use
/// `query::ambient_referrer_bloom`.
#[must_use]
pub fn ambient_link_bloom(doc: &Document) -> LinkBloom {
    fn collect(node: &Node, bloom: &mut LinkBloom) {
        if let NodeKind::Wikilink { target, .. } | NodeKind::Embed { target, .. } = &node.kind {
            bloom.insert_linkpath(target);
        }
        for child in &node.children {
            collect(child, bloom);
        }
    }
    let mut bloom = LinkBloom::default();
    collect(&doc.root, &mut bloom);
    for link in crate::frontmatter_wikilinks(doc) {
        if link.key.is_some() {
            bloom.insert_linkpath(&link.target);
        }
    }
    bloom
}

/// An eager corpus, borrowed or owned, with a lazily built name index. Merely
/// testing the SQL pin does not walk/clone the corpus or build its index.
#[derive(Debug)]
pub struct EagerCatalog<'a> {
    docs: Cow<'a, Docs>,
    index: OnceLock<CorpusIndex>,
    secondary_prefixes: Option<Vec<String>>,
}
impl<'a> EagerCatalog<'a> {
    #[must_use]
    pub fn new(docs: &'a Docs) -> Self {
        Self {
            docs: Cow::Borrowed(docs),
            index: OnceLock::new(),
            secondary_prefixes: None,
        }
    }
    /// Attach explicit normalized `secondary:` prefixes from the workspace
    /// domain (required when `meridian/domain.md` is self-ignored or legacy
    /// `mdfs_config.yaml` is in use). An explicit empty slice overrides any
    /// `meridian/domain.md` entry in `docs`.
    #[must_use]
    pub fn with_secondary_prefixes(mut self, prefixes: &[String]) -> Self {
        let normalized = crate::normalize_secondary_prefixes(prefixes);
        if let Some(index) = self.index.get_mut() {
            index.set_secondary_prefixes(&normalized);
        }
        self.secondary_prefixes = Some(normalized);
        self
    }
    /// The documents this catalog serves.
    #[must_use]
    pub fn docs(&self) -> &Docs {
        &self.docs
    }
}
impl EagerCatalog<'static> {
    /// A catalog that owns its corpus, for a host with no longer-lived owner.
    #[must_use]
    pub fn owned(docs: Docs) -> Self {
        Self {
            docs: Cow::Owned(docs),
            index: OnceLock::new(),
            secondary_prefixes: None,
        }
    }
}
#[derive(Debug)]
struct EagerLease<'a>(&'a Document);
impl DocumentLease for EagerLease<'_> {
    fn document(&self) -> io::Result<&Document> {
        Ok(self.0)
    }
}
/// A lease on a document its owner already holds in memory: it cannot fault
/// and releases nothing.
#[must_use]
pub fn resident_lease(doc: &Document) -> Box<dyn DocumentLease + '_> {
    Box::new(EagerLease(doc))
}
impl DocumentCatalog for EagerCatalog<'_> {
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &NodeRev)> + '_> {
        Box::new(
            self.docs
                .iter()
                .map(|(path, doc)| (path.as_str(), &doc.root.node_rev)),
        )
    }
    fn revision(&self, path: &str) -> Option<&NodeRev> {
        self.docs.get(path).map(|doc| &doc.root.node_rev)
    }
    fn index(&self) -> &CorpusIndex {
        self.index.get_or_init(|| {
            let mut index = CorpusIndex::new();
            for (path, doc) in self.docs() {
                index.insert(path, doc);
            }
            if let Some(prefixes) = &self.secondary_prefixes {
                index.set_secondary_prefixes(prefixes);
            }
            index
        })
    }
    fn secondary_prefixes(&self) -> Cow<'_, [String]> {
        if let Some(prefixes) = &self.secondary_prefixes {
            return Cow::Borrowed(prefixes.as_slice());
        }
        if let Some(index) = self.index.get() {
            return Cow::Borrowed(index.secondary_prefixes());
        }
        match self.docs.get(crate::DOMAIN_CONFIG_PATH) {
            Some(doc) => Cow::Owned(crate::secondary_prefixes_from_doc(doc)),
            None => Cow::Borrowed(&[]),
        }
    }
    fn link_roots(&self) -> BTreeSet<MountName> {
        self.docs.values().flat_map(|doc| link_roots(doc)).collect()
    }
    fn pin(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        Ok(self.docs.get(path).map(|doc| resident_lease(doc)))
    }
}

/// Metadata-only view used by the sole reference resolver. Missing mounted
/// metadata means the root was not loaded, distinct from a missing member.
pub trait NameCorpus: Debug {
    fn contains(&self, root: Option<&MountName>, path: &str) -> bool;
    fn root_index(&self, root: &MountName) -> Option<&CorpusIndex>;
    /// The content fingerprint of mounted root `root`, when known. Two
    /// generations of `root` with the same fingerprint and identical
    /// `root_index(root).secondary_prefixes()` have identical membership and
    /// name-resolution outcomes.
    fn root_fingerprint(&self, _root: &MountName) -> Option<&str> {
        None
    }
}
impl NameCorpus for RootedCorpus<'_> {
    fn contains(&self, root: Option<&MountName>, path: &str) -> bool {
        match root {
            None => self.ambient.contains_key(path),
            Some(root) => self
                .mounted
                .get(root)
                .is_some_and(|r| r.docs.contains_key(path)),
        }
    }
    fn root_index(&self, root: &MountName) -> Option<&CorpusIndex> {
        self.mounted.get(root).map(|r| &r.index)
    }
}

/// Borrow catalogs for name resolution without owning or pinning their bodies.
/// The ambient root's hash domain and disk travel with it, as they do with
/// [`RootedCorpus`]: a face that colours pins needs both questions answered
/// by whoever built the generation.
#[derive(Debug)]
pub struct RootedCatalog<'a> {
    ambient: &'a dyn DocumentCatalog,
    mounted: BTreeMap<MountName, &'a dyn DocumentCatalog>,
    ambient_domain: Option<&'a dyn HashDomain>,
    ambient_disk: Option<&'a dyn AmbientDisk>,
}
impl<'a> RootedCatalog<'a> {
    #[must_use]
    pub fn ambient(catalog: &'a dyn DocumentCatalog) -> Self {
        Self {
            ambient: catalog,
            mounted: BTreeMap::new(),
            ambient_domain: None,
            ambient_disk: None,
        }
    }
    #[must_use]
    pub fn with_root(mut self, name: MountName, catalog: &'a dyn DocumentCatalog) -> Self {
        self.mounted.insert(name, catalog);
        self
    }
    /// Record the hash domain the ambient generation was built under.
    #[must_use]
    pub fn with_hash_domain(mut self, domain: &'a dyn HashDomain) -> Self {
        self.ambient_domain = Some(domain);
        self
    }
    /// Record the disk the ambient generation was built from.
    #[must_use]
    pub fn with_ambient_disk(mut self, disk: &'a dyn AmbientDisk) -> Self {
        self.ambient_disk = Some(disk);
        self
    }
    /// The ambient root's generation.
    #[must_use]
    pub fn ambient_catalog(&self) -> &'a dyn DocumentCatalog {
        self.ambient
    }
    /// One mounted root's generation, by canonical name.
    #[must_use]
    pub fn root(&self, name: &MountName) -> Option<&'a dyn DocumentCatalog> {
        self.mounted.get(name).copied()
    }
    /// [`RootedCorpus::in_hash_domain`], with the same `None` = cannot say.
    #[must_use]
    pub fn in_hash_domain(&self, root: Option<&MountName>, path: &str) -> Option<bool> {
        match root {
            None => self.ambient_domain.map(|d| d.contains(path)),
            Some(_) => None,
        }
    }
    /// [`RootedCorpus::on_ambient_disk`], with the same `None` = cannot say.
    #[must_use]
    pub fn on_ambient_disk(&self, root: Option<&MountName>, path: &str) -> Option<bool> {
        match root {
            None => self.ambient_disk.and_then(|d| d.exists(path)),
            Some(_) => None,
        }
    }
}
impl NameCorpus for RootedCatalog<'_> {
    fn contains(&self, root: Option<&MountName>, path: &str) -> bool {
        match root {
            None => self.ambient.revision(path).is_some(),
            Some(root) => self
                .mounted
                .get(root)
                .is_some_and(|c| c.revision(path).is_some()),
        }
    }
    fn root_index(&self, root: &MountName) -> Option<&CorpusIndex> {
        self.mounted.get(root).map(|c| c.index())
    }
    fn root_fingerprint(&self, root: &MountName) -> Option<&str> {
        self.mounted.get(root).and_then(|c| c.fingerprint())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_bloom_covers_bare_qualified_md_case_aliases_and_skips_rooted() {
        let mut bloom = LinkBloom::default();
        assert!(!bloom.might_contain_any(&[LinkBloom::mask_for_key("target")]));

        bloom.insert_linkpath("Sub/Target.md");
        bloom.insert_linkpath("area/page");
        bloom.insert_linkpath("sessions:ignored/target");
        bloom.insert_linkpath("");

        // Qualified link matches both full key and basename; case/.md stripped.
        assert!(bloom.might_contain_any(&LinkBloom::masks_for_keys(["sub/target"])));
        assert!(bloom.might_contain_any(&LinkBloom::masks_for_keys(["target"])));
        assert!(bloom.might_contain_any(&LinkBloom::masks_for_keys(["area/page"])));
        assert!(bloom.might_contain_any(&LinkBloom::masks_for_keys(["page"])));

        // Rooted-only link leaves bloom empty.
        let mut rooted_only = LinkBloom::default();
        rooted_only.insert_linkpath("sessions:foo/bar");
        assert_eq!(rooted_only, LinkBloom::default());
    }

    #[test]
    fn path_matches_qualified_key_enforces_whole_segment_suffix() {
        assert!(path_matches_qualified_key("area/page.md", "area/page"));
        assert!(path_matches_qualified_key("sub/area/page.md", "area/page"));
        assert!(path_matches_qualified_key("Sub/Area/Page.MD", "area/page"));
        assert!(!path_matches_qualified_key("xarea/page.md", "area/page"));
        assert!(!path_matches_qualified_key("other/page.md", "area/page"));
        assert!(!path_matches_qualified_key("page.md", "page"));
    }

    #[test]
    fn eager_catalog_with_secondary_prefixes_updates_already_warmed_index() {
        let mut docs = Docs::new();
        let domain_src = "---\nversion: 2\nsecondary:\n  - past/\n---\n# Domain\n".to_owned();
        let parsed = syntax::parse(&domain_src);
        docs.insert(
            crate::DOMAIN_CONFIG_PATH.to_owned(),
            std::sync::Arc::new(crate::build(domain_src, parsed)),
        );
        let catalog = EagerCatalog::new(&docs);
        // Warm OnceLock<CorpusIndex> BEFORE calling with_secondary_prefixes(&[]).
        assert_eq!(catalog.index().secondary_prefixes(), &["past/".to_owned()]);
        let overridden = catalog.with_secondary_prefixes(&[]);
        assert_eq!(overridden.secondary_prefixes().as_ref(), &[] as &[String]);
        assert_eq!(
            overridden.index().secondary_prefixes(),
            &[] as &[String],
            "with_secondary_prefixes must update already-initialized OnceLock<CorpusIndex>"
        );
    }
}
