//! In-memory world model: governed tree (`kind/span/node_rev/hpath`), resolve,
//! CAS-splice validation, Merkle roots — deliberately non-serializable.
//!
//! # Charter
//! **Owns:** derived world model from `syntax`'s dialect stream — governed tree
//! (policy-schema §2), `node_rev` / Merkle roots, `#hpath`/`#^anchor` resolve,
//! CAS splice validation, node-level diff. Ordered generation maps, shared
//! allocation tracking ([`allocation::Seen`]) and the derived corpus name
//! index borrowed by `query` and `policy`. Frozen Go-text heading predicate
//! ([`gotext`]) shared by `wire-map` and `policy` so they cannot drift.
//!
//! **Never:** file I/O (`fs`), persistence (law 2: cold rebuild), protocol types
//! (law 3), body formatting.
//!
//! **No serde on any public type** — model facts reach the wire only via
//! the serving host's projection seam (law 3).

use std::borrow::Cow;
use std::collections::{BTreeMap, btree_map};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use addr::{Addr, AddrError, MountName, MountSet};

pub mod allocation;
pub mod bytes;
pub mod catalog;
pub mod delta;
pub mod fingerprint;
pub mod generation;
pub mod gotext;
pub mod heading_anchor;
pub mod replace_section;
pub use generation::GenerationMap;
pub mod scalar;
pub mod selector;
pub mod walk;

/// Half-open byte range into a file's raw bytes. Distinct from the wire's
/// serializable span on purpose — converting between them is the host's job.
pub type ByteSpan = Range<usize>;

/// Engine-minted `hash-algo` label — `blake3-256(span bytes)[:16]` (contract v2
/// §1; node-rev-merkle-spec §1). Non-native labels stay out of node-rev compare
/// ([`is_native_algo`]) and can never be green. Sole owner so `pin`/`view` agree.
pub const NODE_REV_ALGO: &str = "node-rev";

/// Effect-page `hash-algo` for the v1→v2 supersede (design-2 §6.3: merkle-v1
/// composition with sha256→blake3, norm-v1→raw bytes). Whole-page `v2` pins
/// verify through the same node-rev compare as native `node-rev`.
pub const SUPERSEDE_ALGO_V2: &str = "v2";

/// Whether `algo` is engine-native (`node-rev` | `v2`) for green/red node-rev
/// compare. Other labels (v1, statusd-file-rev, …) are not recomputable here.
/// Fence only — not a renderer.
#[must_use]
pub fn is_native_algo(algo: &str) -> bool {
    algo == NODE_REV_ALGO || algo == SUPERSEDE_ALGO_V2
}

/// Node content hash — CAS token model-side form. Opaque.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeRev(pub String);

/// Merkle root over a file or the corpus. 32-byte guard/freshness cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleRoot(pub String);

/// Parsed frontmatter, document order preserved — wire `keys` must echo
/// document order (B1 predicate 4). Flat `(key, value)` pairs, first occurrence
/// wins; no YAML library (no-serde crate law).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct YamlMap(pub Vec<(String, String)>);

impl YamlMap {
    /// Keys in document order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }
}

/// The governed tree node. Every node carries kind + span + `node_rev` + hpath
/// (`None` for document/frontmatter), per policy-schema §2's guaranteed surface.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub kind: NodeKind,
    pub span: ByteSpan,
    pub node_rev: NodeRev,
    /// Chain of heading texts root → governing heading; delimiter-free array
    /// form (a literal `/` in a heading needs no escaping). Shared: every node
    /// a section governs holds the same chain, and each heading text is stored
    /// once (merkle-spec §6.4).
    pub hpath: Option<Hpath>,
    pub children: Vec<Node>,
}

/// A heading path, shared between the nodes it governs: one reference per
/// node, never a copy of the heading texts.
pub type Hpath = Arc<[Arc<str>]>;

impl Node {
    /// The heading path as owned segments, for an answer or record that
    /// outlives the tree.
    #[must_use]
    pub fn hpath_owned(&self) -> Option<Vec<String>> {
        self.hpath
            .as_deref()
            .map(|chain| chain.iter().map(ToString::to_string).collect())
    }
}

/// The qualifiers of a wikilink or embed (`#heading`, `#^block`, `|alias`),
/// boxed so that [`NodeKind`] stays 40 bytes and [`Node`] 120. A link with no
/// qualifier holds `None` and allocates nothing; a qualified link allocates one
/// box of 72 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkQualifiers {
    pub heading: Option<String>,
    pub block: Option<String>,
    pub alias: Option<String>,
}

impl LinkQualifiers {
    /// The boxed qualifiers, or `None` when all three are absent — so every
    /// tree holds one spelling of an unqualified link.
    #[must_use]
    pub fn from_parts(
        heading: Option<String>,
        block: Option<String>,
        alias: Option<String>,
    ) -> Option<Box<Self>> {
        if heading.is_none() && block.is_none() && alias.is_none() {
            None
        } else {
            Some(Box::new(Self {
                heading,
                block,
                alias,
            }))
        }
    }
}

/// A callout's `type` and `fold`, boxed so that [`NodeKind`] stays 40 bytes;
/// each callout allocates one box of 48 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalloutInfo {
    pub r#type: String,
    pub fold: String,
}

/// Model node kinds — the policy-schema §2 vocabulary. Richer than the wire's
/// flat kind enum (sections, paragraphs, lists exist here); the wire projection
/// is the host's.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Document {
        path: String,
        line_count: u32,
    },
    Frontmatter {
        map: YamlMap,
    },
    Section {
        heading_text: String,
        level: u8,
    },
    Heading {
        text: String,
        level: u8,
    },
    Paragraph,
    List,
    ListItem,
    TaskItem {
        checked: bool,
        depth: u32,
    },
    CodeBlock {
        lang: String,
        unterminated: bool,
    },
    Callout(Box<CalloutInfo>),
    Table,
    Wikilink {
        target: String,
        qualifiers: Option<Box<LinkQualifiers>>,
    },
    Link {
        target: String,
    },
    Embed {
        target: String,
        qualifiers: Option<Box<LinkQualifiers>>,
    },
    Anchor {
        name: String,
    },
    Tag {
        name: String,
    },
    /// Wire-observable leaf — every dialect construct is representable.
    InlineCode,
    /// Wire-observable leaf.
    Comment,
}

/// One parsed file: the tree plus the raw bytes it was derived from — spans
/// index into `raw`.
#[derive(Debug, Clone)]
pub struct Document {
    /// Immutable UTF-8 body, shared with other byte-level owners without a
    /// payload copy. The parsed tree's spans borrow this exact version.
    pub raw: Arc<String>,
    pub root: Node,
    /// Cached file-level norm-v2 anchor removal ranges (`syntax::anchor_removals`),
    /// precomputed from `nodes` in [`build_shared`] and populated lazily on first
    /// fingerprint read for documents restored via [`Document::from_parts`].
    /// Empty slices make no heap allocation.
    pub(crate) anchor_removals: OnceLock<Box<[ByteSpan]>>,
}

impl Document {
    /// Assemble a document from an already-validated raw body and root tree
    /// (for instance when decoding from the parse cache). Anchor removals are
    /// derived lazily on the first fingerprint read; callers that census a
    /// retained document via [`allocation::document`] before fingerprinting it
    /// should build via [`build_shared`] (which pre-populates the cache).
    #[must_use]
    pub fn from_parts(raw: Arc<String>, root: Node) -> Self {
        Self {
            raw,
            root,
            anchor_removals: OnceLock::new(),
        }
    }

    /// Decompose into raw body and parsed root tree, dropping derived caches.
    #[must_use]
    pub fn into_parts(self) -> (Arc<String>, Node) {
        (self.raw, self.root)
    }
}

/// The parsed corpus: workspace-relative path → shared parsed document.
///
/// Documents are immutable once built (`model` law: derived, disposable), so
/// a generation shares unchanged pages and the documents they reference.
pub type Docs = GenerationMap<String, Arc<Document>>;

/// The ordered leaf digests of one generation (merkle-spec §6.8).
pub type Leaves = GenerationMap<std::path::PathBuf, [u8; 32]>;

/// Build the governed tree from `syntax`'s dialect stream — the syntax→model
/// seam.
///
/// Structure: `Document` root (span = whole file) → an optional `Frontmatter`
/// node then heading-nested `Section` nodes; leaf dialect constructs attach to
/// the deepest section that spans them. Every node carries
/// `node_rev = blake3-256(span bytes)[:16]` (contract §1), so the root's
/// `node_rev` equals `file_rev` by construction.
#[must_use]
pub fn build(raw: String, nodes: Vec<syntax::DialectNode>) -> Document {
    build_shared(Arc::new(raw), nodes)
}

/// Build the same governed tree as [`build`] while retaining an existing
/// immutable UTF-8 allocation (merkle §6.8).
#[must_use]
pub fn build_shared(raw: Arc<String>, nodes: Vec<syntax::DialectNode>) -> Document {
    use syntax::DialectKind as D;

    // Derive file-level anchor removal ranges once while the dialect stream is
    // in hand, so later fingerprint mint/verify calls never re-parse `raw`.
    let anchor_removals = OnceLock::new();
    let _ =
        anchor_removals.set(syntax::anchor_removals_from_nodes(&raw, &nodes).into_boxed_slice());

    // Host-candidate blocks for anchor attachment (F-R4 Obsidian parity):
    // heading lines plus the leaf dialect blocks, collected before the node
    // walk so every anchor sees the whole block inventory.
    let hosts: Vec<ByteSpan> = nodes
        .iter()
        .filter_map(|n| match n.kind {
            D::Heading { .. } | D::Fence { .. } | D::Callout { .. } | D::Table | D::Task { .. } => {
                Some(n.span.clone())
            }
            _ => None,
        })
        .collect();
    let fm_span: Option<ByteSpan> = nodes
        .iter()
        .find_map(|n| matches!(n.kind, D::Frontmatter { .. }).then(|| n.span.clone()));

    let mut frontmatter: Option<Node> = None;
    let mut headings: Vec<(usize, u8, String)> = Vec::new();
    let mut leaves: Vec<Node> = Vec::new();

    for node in nodes {
        let syntax::DialectNode { kind, span } = node;
        match kind {
            D::Frontmatter { .. } => {
                // Fence-to-fence, terminator-inclusive (§18 row 3): the model
                // frontmatter node is span-lawed with the section
                // (newline-inclusive) family, so extend over the terminator
                // `syntax` trimmed off the closing fence.
                let span = span.start..extend_terminator(raw.as_bytes(), span.end);
                let map = parse_frontmatter(&raw, &span);
                frontmatter = Some(leaf_node(&raw, NodeKind::Frontmatter { map }, span));
            }
            D::Heading { level, text } => headings.push((span.start, level, text)),
            other => {
                if let Some(kind) = leaf_kind(other) {
                    // An anchor's model node carries its host block-leaf span,
                    // not the inline `^id` marker span `syntax` emits (§2.1 /
                    // §4.1 / §6.3). Every other leaf keeps its span.
                    let span = match kind {
                        NodeKind::Anchor { .. } => {
                            anchor_host_span(raw.as_bytes(), &span, &hosts, fm_span.as_ref())
                        }
                        _ => span,
                    };
                    leaves.push(leaf_node(&raw, kind, span));
                }
            }
        }
    }

    let mut items = section_nodes(&raw, &headings);
    items.extend(leaves);
    items.extend(frontmatter);

    let root_span = 0..raw.len();
    let mut root = Node {
        kind: NodeKind::Document {
            path: String::new(),
            line_count: u32::try_from(raw.lines().count()).unwrap_or(u32::MAX),
        },
        node_rev: node_rev(raw.as_bytes(), &root_span),
        span: root_span,
        hpath: None,
        children: nest_by_containment(items),
    };
    sort_tree(&mut root);
    assign_hpath(&mut root);

    Document {
        raw,
        root,
        anchor_removals,
    }
}

/// The host block-leaf span for an anchor whose inline `^id` marker occupies
/// `marker` — standard Obsidian block-reference attachment (F-R4 ruling,
/// 2026-08-13; ground truth: Obsidian 1.13.6's own block cache, pinned in
/// `tests/obsidian_block_parity.rs`). Spans are terminator-excluded
/// (contract §1 leaf-block law; the write-target is this host block).
///
/// - **Tail id** (content precedes the marker on its line): the enclosing
///   leaf block — a `hosts` block containing the line (whole callout/table;
///   a heading or task line), a list ITEM line (item grain, never the list),
///   else the whole contiguous paragraph run.
/// - **Own-line id**: attaches to the nearest preceding block, skipping
///   blank lines and other marker-only lines, marker line excluded — except
///   directly below a paragraph or list-item line (no blank), where it JOINS
///   that block, marker line included (lazy continuation). A blank-separated
///   id below a list hosts the whole contiguous list.
/// - **No preceding block** (document start / only frontmatter above) or a
///   caret inside the frontmatter (literal YAML): the marker's own line —
///   the anchor stays resolvable at line grain; the face planes exclude the
///   frontmatter case.
fn anchor_host_span(
    bytes: &[u8],
    marker: &ByteSpan,
    hosts: &[ByteSpan],
    fm: Option<&ByteSpan>,
) -> ByteSpan {
    let line = line_around(bytes, marker.start);
    let in_fm = |l: &ByteSpan| fm.is_some_and(|f| f.start <= l.start && l.end <= f.end);
    if in_fm(&line) {
        return line;
    }
    let own_line = bytes[line.start..marker.start]
        .iter()
        .all(u8::is_ascii_whitespace);
    if !own_line {
        // Tail id: the enclosing leaf block.
        if let Some(h) = smallest_host(hosts, line.start) {
            return h;
        }
        if is_list_line(bytes, &line) {
            return line;
        }
        return paragraph_run(bytes, hosts, fm, &line, &line);
    }
    // Own-line id: scan upward to the nearest content line; blank lines and
    // other marker-only lines are transparent to attachment.
    let mut gap = false;
    let mut probe = line.clone();
    loop {
        let Some(prev) = prev_line(bytes, &probe) else {
            return line; // document start: the marker keeps its own line
        };
        if in_fm(&prev) {
            return line; // only frontmatter above: the marker keeps its line
        }
        if is_blank(bytes, &prev) {
            gap = true;
            probe = prev;
            continue;
        }
        if is_marker_only_line(bytes, &prev) {
            probe = prev;
            continue;
        }
        if let Some(h) = smallest_host(hosts, prev.start) {
            return h;
        }
        if is_list_line(bytes, &prev) {
            // Direct-below joins the ITEM (item + marker line); a blank gap
            // attaches to the whole contiguous list.
            return if gap {
                list_run(bytes, &prev)
            } else {
                prev.start..line.end
            };
        }
        // Paragraph target: a direct-below marker joins the run (lazy
        // continuation, marker line included); a gap keeps it outside.
        let last = if gap { prev.clone() } else { line };
        return paragraph_run(bytes, hosts, fm, &prev, &last);
    }
}

/// The line containing byte `pos`: start-of-line → line end, terminator
/// excluded (`\n` and a preceding `\r`).
fn line_around(bytes: &[u8], pos: usize) -> ByteSpan {
    let start = bytes[..pos]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |p| p + 1);
    let mut end = bytes[pos..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |p| pos + p);
    if end > start && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    start..end
}

/// The line before the one starting at `cur.start`, terminator-excluded.
fn prev_line(bytes: &[u8], cur: &ByteSpan) -> Option<ByteSpan> {
    if cur.start == 0 {
        return None;
    }
    Some(line_around(bytes, cur.start - 1))
}

fn is_blank(bytes: &[u8], line: &ByteSpan) -> bool {
    bytes[line.clone()].iter().all(u8::is_ascii_whitespace)
}

/// A line that is exactly one block-id marker (the scanner's own-line shape):
/// optional whitespace, `^` + `[A-Za-z0-9-]+`, optional trailing whitespace.
fn is_marker_only_line(bytes: &[u8], line: &ByteSpan) -> bool {
    let s = &bytes[line.clone()];
    let s = trim_ascii(s);
    let Some(rest) = s.strip_prefix(b"^") else {
        return false;
    };
    !rest.is_empty() && rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let [b, rest @ ..] = s
        && b.is_ascii_whitespace()
    {
        s = rest;
    }
    while let [rest @ .., b] = s
        && b.is_ascii_whitespace()
    {
        s = rest;
    }
    s
}

/// A list-item line: optional indent, then a `-`/`*`/`+` bullet or an
/// ordered `1.`/`1)` marker followed by a space or line end.
fn is_list_line(bytes: &[u8], line: &ByteSpan) -> bool {
    let s = trim_ascii(&bytes[line.clone()]);
    if s.starts_with(b"- ") || s.starts_with(b"* ") || s.starts_with(b"+ ") {
        return true;
    }
    if s == b"-" || s == b"*" || s == b"+" {
        return true;
    }
    let digits = s.iter().take_while(|b| b.is_ascii_digit()).count();
    digits > 0
        && s.get(digits).is_some_and(|b| *b == b'.' || *b == b')')
        && s.get(digits + 1).is_none_or(|b| *b == b' ')
}

/// The innermost host block containing byte `pos` (largest start; shortest
/// span on a tie).
fn smallest_host(hosts: &[ByteSpan], pos: usize) -> Option<ByteSpan> {
    hosts
        .iter()
        .filter(|h| h.start <= pos && pos < h.end)
        .max_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then((b.end - b.start).cmp(&(a.end - a.start)))
        })
        .cloned()
}

/// The maximal contiguous paragraph run through `first`..`last`: extended
/// over adjacent lines that are non-blank, outside every host block and the
/// frontmatter, and not list-item lines. Returns `run_start..run_end`
/// terminator-excluded.
fn paragraph_run(
    bytes: &[u8],
    hosts: &[ByteSpan],
    fm: Option<&ByteSpan>,
    first: &ByteSpan,
    last: &ByteSpan,
) -> ByteSpan {
    let in_run = |l: &ByteSpan| {
        !is_blank(bytes, l)
            && smallest_host(hosts, l.start).is_none()
            && !fm.is_some_and(|f| f.start <= l.start && l.end <= f.end)
            && !is_list_line(bytes, l)
    };
    let mut start = first.clone();
    while let Some(prev) = prev_line(bytes, &start) {
        if !in_run(&prev) {
            break;
        }
        start = prev;
    }
    let mut end = last.clone();
    while let Some(next) = next_line(bytes, &end) {
        if !in_run(&next) {
            break;
        }
        end = next;
    }
    start.start..end.end
}

/// The line after the one ending at `cur.end`, terminator-excluded; `None`
/// at end of input.
fn next_line(bytes: &[u8], cur: &ByteSpan) -> Option<ByteSpan> {
    let mut pos = cur.end;
    if pos < bytes.len() && bytes[pos] == b'\r' {
        pos += 1;
    }
    if pos < bytes.len() && bytes[pos] == b'\n' {
        pos += 1;
    } else {
        return None; // unterminated last line
    }
    if pos >= bytes.len() {
        return None;
    }
    Some(line_around(bytes, pos))
}

/// The whole contiguous list around item line `item`: adjacent non-blank
/// lines that are list-item lines or indented continuations.
fn list_run(bytes: &[u8], item: &ByteSpan) -> ByteSpan {
    let in_list = |l: &ByteSpan| {
        !is_blank(bytes, l)
            && (is_list_line(bytes, l)
                || bytes[l.clone()]
                    .first()
                    .is_some_and(|b| *b == b' ' || *b == b'\t'))
    };
    let mut start = item.clone();
    while let Some(prev) = prev_line(bytes, &start) {
        if !in_list(&prev) {
            break;
        }
        start = prev;
    }
    let mut end = item.clone();
    while let Some(next) = next_line(bytes, &end) {
        if !in_list(&next) {
            break;
        }
        end = next;
    }
    start.start..end.end
}

/// A leaf/standalone node with its span-derived `node_rev` and no children yet.
fn leaf_node(raw: &str, kind: NodeKind, span: ByteSpan) -> Node {
    Node {
        node_rev: node_rev(raw.as_bytes(), &span),
        kind,
        span,
        hpath: None,
        children: Vec::new(),
    }
}

/// Section nodes from the heading list: a section runs from its heading start to
/// the next heading of level ≤ its own, else EOF — newline-inclusive,
/// heading-inclusive (contract §1 span sub-laws / compute.py `sections`).
fn section_nodes(raw: &str, headings: &[(usize, u8, String)]) -> Vec<Node> {
    let len = raw.len();
    headings
        .iter()
        .enumerate()
        .map(|(i, (start, level, text))| {
            let end = headings[i + 1..]
                .iter()
                .find(|(_, l, _)| *l <= *level)
                .map_or(len, |(s, _, _)| *s);
            leaf_node(
                raw,
                NodeKind::Section {
                    heading_text: text.clone(),
                    level: *level,
                },
                *start..end,
            )
        })
        .collect()
}

/// Fold a flat node list into a containment forest: sort so a container precedes
/// everything it spans (start asc, end desc), then stack — an item the stack top
/// spans becomes its child, otherwise the top closes and joins its own parent.
fn nest_by_containment(mut items: Vec<Node>) -> Vec<Node> {
    items.sort_by(span_order);
    let mut stack: Vec<Node> = Vec::new();
    let mut forest: Vec<Node> = Vec::new();
    let close = |done: Node, stack: &mut Vec<Node>, forest: &mut Vec<Node>| match stack.last_mut() {
        Some(parent) => parent.children.push(done),
        None => forest.push(done),
    };
    for item in items {
        while let Some(top) = stack.last() {
            if top.span.start <= item.span.start && item.span.end <= top.span.end {
                break; // top contains item
            }
            if let Some(done) = stack.pop() {
                close(done, &mut stack, &mut forest);
            }
        }
        stack.push(item);
    }
    while let Some(done) = stack.pop() {
        close(done, &mut stack, &mut forest);
    }
    forest
}

/// `node_rev = blake3-256(span bytes)[:16]` — 16 lowercase hex (contract §1).
/// Slices raw bytes (not `&str`) so a span is never asked to be char-aligned.
fn node_rev(bytes: &[u8], span: &ByteSpan) -> NodeRev {
    NodeRev(blake3::hash(&bytes[span.clone()]).to_hex().as_str()[..16].to_string())
}

/// Whether a claimed node revision matches a valid UTF-8 span of these bytes.
/// Invalid spans answer false; the hash algorithm remains owned by this crate.
#[must_use]
pub fn node_rev_matches(raw: &str, span: &ByteSpan, claimed: &NodeRev) -> bool {
    raw.get(span.clone())
        .is_some_and(|bytes| node_rev(bytes.as_bytes(), &(0..bytes.len())) == *claimed)
}

/// The §1 total order: span.start asc, span.end desc (container before contained),
/// then kind ordinal.
fn span_order(a: &Node, b: &Node) -> std::cmp::Ordering {
    a.span
        .start
        .cmp(&b.span.start)
        .then(b.span.end.cmp(&a.span.end))
        .then(kind_ordinal(&a.kind).cmp(&kind_ordinal(&b.kind)))
}

/// Include a single trailing line terminator (`\n` or `\r\n`) — the closing
/// fence's own terminator, making the frontmatter node fence-to-fence (§18 row 3).
fn extend_terminator(bytes: &[u8], mut end: usize) -> usize {
    if end < bytes.len() && bytes[end] == b'\r' {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'\n' {
        end += 1;
    }
    end
}

/// Exclude a single trailing line terminator (`\n` or the full `\r\n` pair) —
/// the §1 leaf-block law, and the exact inverse of [`extend_terminator`]. Full
/// terminator, never a naive `-1`: `\n` ⇒ 1, `\r\n` ⇒ 2, a terminator-less
/// line ⇒ 0.
fn trim_terminator(bytes: &[u8], start: usize, mut end: usize) -> usize {
    if end > start && bytes[end - 1] == b'\n' {
        end -= 1;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
    }
    end
}

/// Model's own flat-frontmatter parse (top-level `key: value`, column 0) — the
/// keys authority, not `syntax`'s best-effort list. No serde/YAML crate
/// (no-serde crate law). Key order is document order, first occurrence wins —
/// the wire `keys` surface echoes it verbatim (B1 predicate 4).
fn parse_frontmatter(raw: &str, span: &ByteSpan) -> YamlMap {
    let block = raw.get(span.clone()).unwrap_or_default();
    let mut pairs: Vec<(String, String)> = Vec::new();
    let all: Vec<&str> = block.lines().collect();
    for (index, line) in all.iter().copied().enumerate() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed.is_empty() {
            continue;
        }
        if let Some((key, colon)) = fm_top_key(line) {
            let key = key.to_string();
            if pairs.iter().all(|(k, _)| *k != key) {
                let remainder = line[colon + 1..].trim();
                // A block scalar keeps its value on the following lines: read
                // it through the ONE decoder both faces share, so the flat map
                // stops publishing the indicator byte (card
                // `mrd-frontmatter-block-scalar-decoder-gap`). Every other
                // shape is the key line's remainder, exactly as before.
                let value = match block_header(remainder) {
                    Some(header) => fm_block_scalar(&all, index, header),
                    None => remainder.to_string(),
                };
                pairs.push((key, value));
            }
        }
    }
    YamlMap(pairs)
}

/// The top-level key a frontmatter line opens, and the colon's byte offset in
/// the line: column 0, not a comment, first colon, quotes trimmed, never
/// empty. The one key rule [`parse_frontmatter`] indexes by and
/// [`frontmatter_wikilinks`] attributes links by, so a link's `key` is always
/// a key the `frontmatter` map carries.
fn fm_top_key(line: &str) -> Option<(&str, usize)> {
    if line.starts_with([' ', '\t']) || line.trim().starts_with('#') || fm_is_col0_item(line) {
        return None;
    }
    let colon = line.find(':')?;
    let key = line[..colon].trim().trim_matches(['"', '\'']);
    (!key.is_empty()).then_some((key, colon))
}

/// A column-0 YAML block-sequence entry — `- item`, or a bare `-`. YAML lets a
/// sequence sit at its key's own indentation, so such a line is an item of the
/// key above it and never a key of its own, whatever its text holds after the
/// marker (`- http://x` carries a colon). The `---` fence is not one.
fn fm_is_col0_item(line: &str) -> bool {
    fm_item_text(line.trim_end()).is_some()
}

/// The text of one block-sequence entry, its line already trimmed: what
/// follows `- `, or `""` for a bare `-`. `None` when the line is not an entry
/// — YAML's entry marker is a dash then a space, so `-foo` is a plain scalar
/// and `-<TAB>x` is refused, as a YAML parser refuses it.
fn fm_item_text(trimmed: &str) -> Option<&str> {
    if trimmed == "-" {
        return Some("");
    }
    trimmed.strip_prefix("- ").map(str::trim)
}

/// One `[[target#frag|alias]]` a grammar scan found in plain text: the target
/// slot's byte range within that text, and the target itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedWikilink {
    /// The bytes after the opening `[[`, up to the fragment, the alias, or
    /// the closing `]]`.
    pub range: ByteSpan,
    /// The target as written, without its `#fragment` and `|alias`.
    pub target: String,
}

/// The wikilink grammar scanned over text no parse owns: `[[target#frag|alias]]`,
/// no newline inside, the slot ending at the fragment or the alias. An empty
/// target (a same-page `[[#^x]]`) is not returned.
///
/// Its callers read text that yields no link node: the frontmatter block,
/// link-free by the ground-truth law ([`frontmatter_wikilinks`]), and a canvas
/// text node, a fragment of markdown inside a JSON string. An embed's `!`
/// sits outside the `[[`, so it is found here as its target alone.
#[must_use]
pub fn scan_wikilinks(text: &str) -> Vec<ScannedWikilink> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(open) = text[at..].find("[[") {
        let start = at + open + 2;
        let Some(close) = text[start..].find("]]") else {
            break;
        };
        let inner = &text[start..start + close];
        if !inner.contains('\n') && !inner.starts_with('[') {
            let len = inner.find(['#', '|']).unwrap_or(inner.len());
            if len > 0 {
                out.push(ScannedWikilink {
                    range: start..start + len,
                    target: inner[..len].to_owned(),
                });
            }
        }
        at = start + close + 2;
    }
    out
}

/// One wikilink inside a document's frontmatter block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmWikilink {
    /// The top-level key whose value holds the link — the last key line at or
    /// before it, by [`fm_top_key`]'s rule. `None` for a link before the
    /// first key line.
    pub key: Option<String>,
    /// The target slot, in whole-document byte offsets.
    pub slot: ByteSpan,
    /// The target as written, without its `#fragment` and `|alias`.
    pub target: String,
}

/// Every wikilink in the document's frontmatter block, in byte order, each
/// with the top-level key whose value holds it — whatever the value's form:
/// a quoted scalar, a flow or block list, a comma-joined string, or prose.
/// The one frontmatter link scanner: the move door rewrites these slots and
/// the `frontmatter_link` relation lists these links (`wire-contract.md`
/// § A.11).
#[must_use]
pub fn frontmatter_wikilinks(doc: &Document) -> Vec<FmWikilink> {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return Vec::new();
    };
    let Some(block) = doc.raw.get(fm.span.clone()) else {
        return Vec::new();
    };
    // Each key line's start offset in the block, in order.
    let mut keys: Vec<(usize, &str)> = Vec::new();
    let mut line_start = 0;
    for line in block.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim() != "---"
            && let Some((key, _)) = fm_top_key(text)
        {
            keys.push((line_start, key));
        }
        line_start += line.len();
    }
    scan_wikilinks(block)
        .into_iter()
        .map(|link| {
            let owner = keys.partition_point(|(start, _)| *start <= link.range.start);
            FmWikilink {
                key: owner.checked_sub(1).map(|i| keys[i].1.to_owned()),
                slot: fm.span.start + link.range.start..fm.span.start + link.range.end,
                target: link.target,
            }
        })
        .collect()
}

/// Map a leaf dialect construct to its model node kind. `Heading`/`Frontmatter`
/// are handled structurally (sections / fm node) and map to no leaf kind.
fn leaf_kind(dk: syntax::DialectKind) -> Option<NodeKind> {
    use syntax::DialectKind as D;
    Some(match dk {
        D::Fence {
            info_string,
            unterminated,
        } => NodeKind::CodeBlock {
            lang: info_string,
            unterminated,
        },
        D::Anchor { id } => NodeKind::Anchor { name: id },
        D::Wikilink {
            target,
            heading,
            block,
            alias,
        } => NodeKind::Wikilink {
            target,
            qualifiers: LinkQualifiers::from_parts(heading, block, alias),
        },
        D::Embed {
            target,
            heading,
            block,
            alias,
        } => NodeKind::Embed {
            target,
            qualifiers: LinkQualifiers::from_parts(heading, block, alias),
        },
        D::Callout { r#type, fold } => NodeKind::Callout(Box::new(CalloutInfo { r#type, fold })),
        D::Task { checked, depth } => NodeKind::TaskItem { checked, depth },
        D::Table => NodeKind::Table,
        D::InlineCode => NodeKind::InlineCode,
        D::Comment => NodeKind::Comment,
        D::Frontmatter { .. } | D::Heading { .. } => return None,
    })
}

/// Deterministic child order (the §1 total order), applied recursively.
fn sort_tree(node: &mut Node) {
    node.children.sort_by(span_order);
    for c in &mut node.children {
        sort_tree(c);
    }
}

/// Assign `hpath` over a whole tree — the chain of governing heading texts.
/// Sections carry their own heading; descendants inherit the governing chain;
/// document/frontmatter and pre-heading nodes have none. The parser and the
/// document codec's restore both run it, so the codec stores no hpath.
pub fn assign_hpath(root: &mut Node) {
    fill_hpath(root, None);
}

/// A section builds its chain once (its ancestors' segment references plus
/// its own text); every other node takes a reference to its governing chain.
fn fill_hpath(node: &mut Node, governing: Option<&Hpath>) {
    let own = if let NodeKind::Section { heading_text, .. } = &node.kind {
        let mut chain: Vec<Arc<str>> = governing.map_or_else(Vec::new, |up| up.to_vec());
        chain.push(Arc::from(heading_text.as_str()));
        Some(Hpath::from(chain))
    } else {
        None
    };
    node.hpath = match &node.kind {
        NodeKind::Document { .. } | NodeKind::Frontmatter { .. } => None,
        NodeKind::Section { .. } => own.clone(),
        _ => governing.cloned(),
    };
    let governing = own.as_ref().or(governing);
    for c in &mut node.children {
        fill_hpath(c, governing);
    }
}

/// Kind ordinal for the total-order tiebreak (declaration order).
fn kind_ordinal(kind: &NodeKind) -> u8 {
    match kind {
        NodeKind::Document { .. } => 0,
        NodeKind::Frontmatter { .. } => 1,
        NodeKind::Section { .. } => 2,
        NodeKind::Heading { .. } => 3,
        NodeKind::Paragraph => 4,
        NodeKind::List => 5,
        NodeKind::ListItem => 6,
        NodeKind::TaskItem { .. } => 7,
        NodeKind::CodeBlock { .. } => 8,
        NodeKind::Callout(_) => 9,
        NodeKind::Table => 10,
        NodeKind::Wikilink { .. } => 11,
        NodeKind::Link { .. } => 12,
        NodeKind::Embed { .. } => 13,
        NodeKind::Anchor { .. } => 14,
        NodeKind::Tag { .. } => 15,
        NodeKind::InlineCode => 16,
        NodeKind::Comment => 17,
    }
}

// resolve

/// One hpath segment — heading text + optional 1-based occurrence among
/// identical siblings (contract §2.1). Model twin of `wire::HpathSeg` (no shared
/// type; the host converts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HpathSeg {
    /// Heading text, matched **byte-exactly** against the containment tree
    /// (the mint plane never case-folds — that is the walk plane's job).
    pub h: String,
    /// 1-based occurrence among identical sibling heading texts. `None` demands
    /// uniqueness: a duplicate with no disambiguator resolves `Ambiguous`
    /// (contract §2.1) — the mint plane never silently picks.
    pub n: Option<u32>,
}

/// A mint-plane ref — the strict fleet grammar (contract §2.1). Three forms,
/// per-segment byte-equality (`hpath`), exact block id (`anchor`), or top-level
/// frontmatter key (`fm_key`). No join string: `#A#a/b` vs `#A#a#b` is
/// unrepresentable here. The Obsidian walk algebra is a **separate** grammar,
/// carried only by [`walk`] — never by this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ref {
    /// `{"hpath":[{"h":"Goals"},{"h":"Q3"}]}` — descend the containment tree
    /// segment by segment, byte-exact.
    Hpath(Vec<HpathSeg>),
    /// `{"anchor":"r-000042"}` — a block id, exact match; mint via [`Ref::anchor`]
    /// so the one block-id charset (§2.4) is enforced.
    Anchor(String),
    /// `{"fm_key":"title"}` — a top-level frontmatter key; the node is the full
    /// key line (the frontmatter plane is nodes, never ref grammar — §2.1).
    FmKey(String),
}

/// A mint-plane anchor id outside the one block-id charset (`[A-Za-z0-9-]`,
/// contract §2.4). `model` is wire-blind, so this is the model-side refusal; the
/// dispatch boundary maps it to the wire `bad_request`. The walk plane does not
/// use it — there the same id is silently dropped (decision 013).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadAnchorId {
    pub id: String,
}

impl Ref {
    /// Build a mint-plane anchor ref, enforcing the one block-id charset. Every
    /// mint position that builds an anchor ref from untrusted input routes
    /// through here rather than `Ref::Anchor` directly.
    ///
    /// # Errors
    /// [`BadAnchorId`] when `id` is empty or bears a char outside `[A-Za-z0-9-]`.
    pub fn anchor(id: impl Into<String>) -> Result<Self, BadAnchorId> {
        let id = id.into();
        if syntax::is_block_id(&id) {
            Ok(Self::Anchor(id))
        } else {
            Err(BadAnchorId { id })
        }
    }
}

/// A resolved splice target: the section (heading line through end of subtree)
/// or the anchor's host block, plus its CAS token.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub span: ByteSpan,
    pub node_rev: NodeRev,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResolveError {
    NotFound,
    /// Duplicate hpaths — carries the candidate list.
    Ambiguous(Vec<Target>),
}

/// The strict mint-plane lookup (contract §2.1) backing `cat`/`toc`/splice
/// targets: an `hpath` walked byte-exactly down the containment tree, an exact
/// block `anchor`, or a top-level `fm_key`. Section span = heading line through
/// end of subtree. Never case-folds, never silently picks — that is the [`walk`]
/// plane's job.
///
/// # Errors
/// [`ResolveError::NotFound`] for a missing ref; [`ResolveError::Ambiguous`]
/// with the candidate list when a duplicate is not disambiguated (an `hpath`
/// segment with no occurrence index, or a duplicate anchor id) → `ambiguous_ref`.
/// An empty hpath addresses the document node (file span), never `NotFound`.
pub fn resolve(doc: &Document, r#ref: &Ref) -> Result<Target, ResolveError> {
    resolve_full(doc, r#ref).map(|r| Target {
        span: r.span,
        node_rev: r.node_rev,
    })
}

/// A fully resolved target: the full node span, its content span (heading
/// stripped for sections; == full span for headingless nodes), and the CAS
/// token. The content span backs `put{at:"content"}`; the full span backs
/// `put{at:"all"}`, `put{at:"end"}` and `match` (§4.4). Internal to validation —
/// the public [`resolve`] projects it to [`Target`].
struct Resolved {
    span: ByteSpan,
    content_span: ByteSpan,
    node_rev: NodeRev,
}

/// Resolve a ref to its full validation surface (span + content span + rev).
fn resolve_full(doc: &Document, r#ref: &Ref) -> Result<Resolved, ResolveError> {
    let bytes = doc.raw.as_bytes();
    match r#ref {
        Ref::Hpath(segs) => resolve_hpath_node(&doc.root, segs).map(|n| resolved_of(n, bytes)),
        Ref::Anchor(id) => resolve_anchor_node(doc, id).map(|n| resolved_of(n, bytes)),
        Ref::FmKey(key) => resolve_fm_key_resolved(doc, key),
    }
}

/// A node's full validation surface.
fn resolved_of(node: &Node, bytes: &[u8]) -> Resolved {
    Resolved {
        content_span: content_span(node, bytes),
        span: node.span.clone(),
        node_rev: node.node_rev.clone(),
    }
}

/// The content span of a node (contract §1 rev sub-laws / §4.4 `put{at:"content"}`):
/// for a `Section`, the bytes after the heading line's terminator to the section
/// end (heading preserved). Every other node has no heading to preserve, so its
/// content span is its full span.
///
/// Public because the body projection's chunk law (`docs/body-projection.md`
/// §2) starts a section's chunk at this span's start — the law has one owner
/// here; a second derivation in the projector would drift silently.
#[must_use]
pub fn content_span(node: &Node, bytes: &[u8]) -> ByteSpan {
    match &node.kind {
        NodeKind::Section { .. } => {
            let start = bytes[node.span.start..node.span.end]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(node.span.end, |p| node.span.start + p + 1);
            start..node.span.end
        }
        _ => node.span.clone(),
    }
}

/// A node's splice target — span + CAS token.
fn target_of(node: &Node) -> Target {
    Target {
        span: node.span.clone(),
        node_rev: node.node_rev.clone(),
    }
}

/// Descend the containment tree one hpath segment at a time, byte-exact on each
/// heading text. A segment matching multiple sibling sections resolves by its
/// 1-based occurrence `n`; without `n`, a duplicate is `Ambiguous` (loud).
fn resolve_hpath_node<'a>(root: &'a Node, segs: &[HpathSeg]) -> Result<&'a Node, ResolveError> {
    // Zero segments = the document node (wire-contract §2.1). The create
    // door's empty `parent_hpath` is this address: a top-level birth appends
    // under the file span, whose rev moves.
    if segs.is_empty() {
        return Ok(root);
    }
    let mut current = root;
    for seg in segs {
        let matches: Vec<&Node> = current
            .children
            .iter()
            .filter(|c| matches!(&c.kind, NodeKind::Section { heading_text, .. } if *heading_text == seg.h))
            .collect();
        current = match (matches.as_slice(), seg.n) {
            ([], _) => return Err(ResolveError::NotFound),
            (_, Some(n)) => {
                let idx = usize::try_from(n).unwrap_or(usize::MAX);
                match idx.checked_sub(1).and_then(|i| matches.get(i)) {
                    Some(node) => node,
                    None => return Err(ResolveError::NotFound),
                }
            }
            ([only], None) => only,
            (many, None) => {
                return Err(ResolveError::Ambiguous(
                    many.iter().map(|n| target_of(n)).collect(),
                ));
            }
        };
    }
    Ok(current)
}

/// Exact block-id lookup over the tree's anchor nodes. A duplicate id in one
/// file is `Ambiguous` (loud) — the mint plane never silently picks; the walk
/// plane follows the app instead (last-wins, silent — [`walk`]).
fn resolve_anchor_node<'a>(doc: &'a Document, id: &str) -> Result<&'a Node, ResolveError> {
    let mut hits: Vec<&Node> = Vec::new();
    collect_anchors(&doc.root, id, &mut hits);
    hits.sort_by_key(|n| n.span.start);
    match hits.as_slice() {
        [] => Err(ResolveError::NotFound),
        [only] => Ok(only),
        many => Err(ResolveError::Ambiguous(
            many.iter().map(|n| target_of(n)).collect(),
        )),
    }
}

/// Anchor nodes whose id matches `id` byte-exactly (mint plane), document order.
fn collect_anchors<'a>(node: &'a Node, id: &str, hits: &mut Vec<&'a Node>) {
    if matches!(&node.kind, NodeKind::Anchor { name } if name == id) {
        hits.push(node);
    }
    for c in &node.children {
        collect_anchors(c, id, hits);
    }
}

/// A top-level frontmatter key → its full value grain (span + rev): the key line
/// plus any indented continuation lines, never the whole fence-to-fence block.
///
/// A scalar or flow value (`title: Plan`, `tags: [a, b]`) has no continuation,
/// so the grain is the single key line, terminator-excluded (§1 leaf law; frozen
/// §4.4 `[4,15]`). A block value extends the grain over every item, so an
/// upsert/replace addresses the whole value and can never orphan the tail.
fn resolve_fm_key_resolved(doc: &Document, key: &str) -> Result<Resolved, ResolveError> {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return Err(ResolveError::NotFound);
    };
    let bytes = doc.raw.as_bytes();
    let block = &fm.span;
    let mut line_start = block.start;
    while line_start < block.end {
        let line_end = fm_line_end(bytes, line_start, block.end);
        let line = &doc.raw[line_start..line_end];
        // top-level keys sit at column 0; match byte-exactly up to the colon.
        if !line.starts_with([' ', '\t'])
            && line
                .split_once(':')
                .is_some_and(|(k, _)| k.trim().trim_matches(['"', '\'']) == key)
        {
            let span = fm_key_grain_span(bytes, line_start, block.end);
            return Ok(Resolved {
                node_rev: node_rev(bytes, &span),
                content_span: span.clone(),
                span,
            });
        }
        line_start = line_end;
    }
    Err(ResolveError::NotFound)
}

/// The end byte (terminator included) of the frontmatter line starting at
/// `start`, clamped to the block end.
fn fm_line_end(bytes: &[u8], start: usize, block_end: usize) -> usize {
    bytes[start..block_end]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(block_end, |p| start + p + 1)
}

/// A frontmatter line with no non-whitespace content (spaces/tabs then its
/// terminator).
fn fm_line_is_blank(bytes: &[u8], start: usize, end: usize) -> bool {
    bytes[start..end]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

/// The full grain span of a top-level frontmatter key whose line starts at
/// `key_line_start`: the key line, extended over every continuation line of a
/// block value — an indented line, or a column-0 sequence entry
/// ([`fm_is_col0_item`]). A blank line is carried only when a later
/// continuation line follows — trailing blanks belong to the inter-key gap.
/// The scan stops at any other column-0 non-blank line or the block end; the
/// returned end excludes the last content line's terminator (§1 leaf law).
fn fm_key_grain_span(bytes: &[u8], key_line_start: usize, block_end: usize) -> ByteSpan {
    let key_line_end = fm_line_end(bytes, key_line_start, block_end);
    let mut grain_end = trim_terminator(bytes, key_line_start, key_line_end);
    let mut cursor = key_line_end;
    while cursor < block_end {
        let line_end = fm_line_end(bytes, cursor, block_end);
        if fm_line_is_blank(bytes, cursor, line_end) {
            // tentative — a blank line joins the value only if a later indented
            // line extends the grain past it.
        } else if matches!(bytes.get(cursor), Some(b' ' | b'\t'))
            || std::str::from_utf8(&bytes[cursor..line_end]).is_ok_and(fm_is_col0_item)
        {
            grain_end = trim_terminator(bytes, cursor, line_end);
        } else {
            // any other column-0 non-blank line: the next key or the closing fence.
            break;
        }
        cursor = line_end;
    }
    key_line_start..grain_end
}

/// The document's frontmatter node, if any.
fn find_frontmatter(node: &Node) -> Option<&Node> {
    if matches!(node.kind, NodeKind::Frontmatter { .. }) {
        return Some(node);
    }
    node.children.iter().find_map(find_frontmatter)
}

/// A planned `fm_key` upsert: the pre-batch target span (disjointness grain),
/// the byte region to replace (zero-width for a create), the composed
/// replacement text, and the honest before-rev the CAS guard compares.
struct FmUpsertPlan {
    target_span: ByteSpan,
    region: ByteSpan,
    text: String,
    before_rev: NodeRev,
}

/// Where a blockless document's synthesized `---` fences land relative to this
/// upsert's line. Every batch edit plans against the same pre-batch bytes, so
/// N block-synthesizing upserts left independent would stack N blocks — only
/// the first parses. Instead the batch opens the block once, extends it, and
/// closes it on the last: the fragments share the 0..0 insertion point and
/// §4.4 same-point inserts apply in request order, concatenating into ONE
/// well-formed block. `Whole` is the lone upsert carrying both fences;
/// irrelevant (unused) when the key or a block already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmBlockSynth {
    Whole,
    Open,
    Mid,
    Close,
}

/// Plan a frontmatter-key upsert against the pre-batch document — the
/// create-or-replace site for `{key}: {value}` (`PutAt::Upsert`). The insertion
/// offset is server-derived (never a client byte offset, D-C1):
/// - key present → replace its full line span; before-rev is the line's rev.
/// - key absent, frontmatter present → insert `{key}: {value}\n` right after the
///   opening `---\n` fence (first-key position); before-rev is the empty
///   insertion point's rev.
/// - no frontmatter → synthesize the `---` block at byte 0, `synth` saying how
///   this upsert's fragment wraps its fences ([`FmBlockSynth`] — batch-mates
///   compose one block, a lone upsert carries the whole).
fn plan_fm_upsert(doc: &Document, key: &str, value: &str, synth: FmBlockSynth) -> FmUpsertPlan {
    let line = format!("{key}: {value}");
    // key present → replace the whole key line (== `at:all` on the fm_key leaf).
    if let Ok(existing) = resolve_fm_key_resolved(doc, key) {
        return FmUpsertPlan {
            target_span: existing.span.clone(),
            region: existing.span,
            text: line,
            before_rev: existing.node_rev,
        };
    }
    // A create has no prior node: the honest before-rev is the born-from-nothing
    // token, minted once for every plane's birth.
    let empty_rev = born_before_rev();
    match find_frontmatter(&doc.root) {
        Some(fm) => {
            let at = fm_insert_offset(doc.raw.as_bytes(), &fm.span);
            FmUpsertPlan {
                target_span: at..at,
                region: at..at,
                text: format!("{line}\n"),
                before_rev: empty_rev,
            }
        }
        None => FmUpsertPlan {
            target_span: 0..0,
            region: 0..0,
            text: match synth {
                FmBlockSynth::Whole => format!("---\n{line}\n---\n"),
                FmBlockSynth::Open => format!("---\n{line}\n"),
                FmBlockSynth::Mid => format!("{line}\n"),
                FmBlockSynth::Close => format!("{line}\n---\n"),
            },
            before_rev: empty_rev,
        },
    }
}

/// The byte region a `remove` on an `fm_key` replaces: the key's resolved grain
/// span PLUS its line terminator (§ A.6.6).
///
/// **The one shape whose region is wider than its target's span, and the width
/// is the point.** A leaf's span excludes its terminator (§1), so striking the
/// span alone would leave that byte standing as a blank line inside the block —
/// the key gone, a byte of it still there. The scan is clamped to the
/// frontmatter block, so it can never eat the closing fence: `fm_line_end`
/// stops at the first `\n` at or after the grain end, which for a well-formed
/// block is the key line's own terminator. `\r\n` is carried whole, because
/// `fm_key_grain_span` trims both bytes.
///
/// **A removal that would EMPTY the block refuses instead — measured, and the
/// measurement overturned this function's first design.** Neither outcome is
/// available: leaving bare fences is corrupting (`---\n---\n` is NOT frontmatter
/// to this engine — `syntax::parse` mints a `Frontmatter` node only from a
/// pulldown `MetadataBlock`, which an empty block does not raise, so the very
/// next property write synthesizes a SECOND block above them); and carrying the
/// fences leaves a blockless document, which the def plane refuses outright
/// (`policy::defs::check::record_meta` reports `unreadable frontmatter: <nil>`
/// for ANY document with no frontmatter, and that refusal is "never forceable").
///
/// So the emptying removal cannot commit either way, and the only question was
/// WHERE it dies. It dies here, naming the block's last key — rather than three
/// layers down in a conformance message about NESTED frontmatter, which is a
/// misdiagnosis of the write that drew it. The door checks
/// [`fm_remove_empties_block`] and refuses (§ A.6.6).
///
/// The region is therefore always the key's grain span PLUS its line terminator.
/// A leaf's span excludes its terminator (§1), and `fm_key`'s grain span covers
/// the key line and every indented continuation line of a block value (§4.4);
/// striking the span alone would leave that terminator standing as a blank line
/// inside the block — the key gone, a byte of it still there. This is the one
/// shape whose replaced region is deliberately WIDER than its target's span.
/// `\r\n` is carried whole, because `fm_key_grain_span` trims both bytes.
///
/// A document with no frontmatter, or a target that is not an `fm_key`, has no
/// terminator to carry: the region is the span verbatim, which makes the shape
/// degrade to exactly `put{at:"all"}` with empty text — the same bytes, the same
/// `target_identity` refusal. The dispatch write door refuses a non-`fm_key`
/// target before it reaches here (§ A.6.6); this is the kernel's honest floor,
/// not a second door.
fn fm_remove_region(doc: &Document, span: &ByteSpan) -> ByteSpan {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return span.clone();
    };
    if span.end >= fm.span.end {
        return span.clone();
    }
    span.start..fm_line_end(doc.raw.as_bytes(), span.end, fm.span.end)
}

/// Whether removing `key` would leave the frontmatter block with no top-level
/// key — the fact the write door refuses on (§ A.6.6).
///
/// `false` when the key does not resolve at all: that is `ref_not_found`'s to
/// answer, and a predicate that claimed "it would empty the block" for a key
/// the block never held would send the caller to fix the wrong thing.
#[must_use]
pub fn fm_remove_empties_block(doc: &Document, key: &str) -> bool {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return false;
    };
    let Ok(resolved) = resolve_fm_key_resolved(doc, key) else {
        return false;
    };
    let bytes = doc.raw.as_bytes();
    let removed = resolved.span.start..fm_line_end(bytes, resolved.span.end, fm.span.end);
    !fm_block_has_key_outside(bytes, &fm.span, &removed)
}

/// Whether any top-level frontmatter key line survives once `removed` is struck
/// out of `block`.
///
/// Walks the block with the SAME line loop [`resolve_fm_key_resolved`] reads
/// keys through, so the two can never disagree about what counts as a key: the
/// `---` fences carry no colon and are skipped by construction, and an indented
/// continuation line is not a key. A shadowed duplicate (§ A.6.3a — `fm_key`
/// addresses the first occurrence) counts as a survivor: after the first is
/// struck the second becomes the reachable key, so the block is not empty.
fn fm_block_has_key_outside(bytes: &[u8], block: &ByteSpan, removed: &ByteSpan) -> bool {
    let mut line_start = block.start;
    while line_start < block.end {
        let line_end = fm_line_end(bytes, line_start, block.end);
        let is_key = !matches!(bytes.get(line_start), Some(b' ' | b'\t'))
            && bytes[line_start..line_end].contains(&b':')
            && !std::str::from_utf8(&bytes[line_start..line_end]).is_ok_and(fm_is_col0_item);
        if is_key && !(removed.start <= line_start && line_start < removed.end) {
            return true;
        }
        line_start = line_end;
    }
    false
}

/// The byte offset just past a frontmatter block's opening `---\n` fence — where
/// a new key line inserts (first-key position, keeping the block well-formed).
/// The block always opens with `---` + a terminator (the syntax fm gate); a
/// terminator-less block (never emitted by the parser) falls back to the block
/// start.
fn fm_insert_offset(bytes: &[u8], block: &ByteSpan) -> usize {
    let mut i = block.start;
    while i < block.end && bytes[i] != b'\n' {
        i += 1;
    }
    if i < block.end { i + 1 } else { block.start }
}

/// The pre-batch armed before-fact for an `fm_key` upsert target: the existing
/// key line's span + rev when present, else the empty insertion point's span +
/// the empty-span rev (a create has no prior node). `value` does not affect it.
#[must_use]
pub fn fm_upsert_before(doc: &Document, key: &str) -> Target {
    let plan = plan_fm_upsert(doc, key, "", FmBlockSynth::Whole);
    Target {
        span: plan.target_span,
        node_rev: plan.before_rev,
    }
}

/// The born-from-nothing before-token — blake3("")[:16]
/// (`af1349b9f5f9a1a6`). Every birth's armed `node_rev_before`
/// (wire-contract A.6.3a′ teaching row and the create-door law): not a claim
/// that an empty node existed — the op says birth, the token says
/// born-from-nothing.
#[must_use]
pub fn born_before_rev() -> NodeRev {
    node_rev(&[], &(0..0))
}

// CAS-splice validation — here; execution in `fs`

/// Where a `put` writes within its resolved target (contract §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PutAt {
    /// Replace the full span, heading included.
    All,
    /// Replace the content span, heading preserved (§1 content-span law; ==
    /// full span for a headingless target — see [`content_span`]).
    Content,
    /// Insert `text` at the span-end byte — raw byte concatenation, no
    /// synthesized separator (§4.4 `at:"end"` law). `text` that must begin a new
    /// line carries its own leading `\n`; a result that loses containment
    /// refuses [`SpliceVerdict::WouldCorrupt`].
    End,
    /// Set a frontmatter key (create-or-replace) — valid only on a
    /// [`Ref::FmKey`] target. `text` is the value; the server composes
    /// `{key}: {value}` and replaces, inserts, or synthesizes the `---` block
    /// (see [`plan_fm_upsert`]). The insertion offset is derived from the
    /// document — never client-supplied (D-C1).
    Upsert,
}

/// The three edit shapes (contract §4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditKind {
    /// Edit-exact: `old` must occur exactly once in the target's full span
    /// bytes; replaced by `new`. Zero → `no_match`, two+ → `not_unique{matches}`
    /// (§5.2). No regex, no fuzz; matched server-side.
    Match { old: String, new: String },
    /// Whole-slot write at a [`PutAt`] position.
    Put { at: PutAt, text: String },
    /// Strike a frontmatter key line out of the block (§ A.6.6) — the one
    /// IDENTITY shape, valid only on a [`Ref::FmKey`] target (the dispatch
    /// write door refuses every other target before it reaches here).
    ///
    /// Planned by [`plan_fm_remove`]: the region is the key's grain span PLUS
    /// its line terminator, replaced by nothing. An absent key refuses
    /// [`SpliceVerdict::RefNotFound`] through the ordinary resolve gate.
    Remove,
}

/// One edit in a batch: a target ref, the edit shape, an optional per-node CAS
/// guard. There is no span field — a client cannot supply a byte offset, so the
/// wrong-offset write is unrepresentable (D-C1, §4.4). The model twin of
/// `wire::Edit`; the crates never share a type (no-serde law).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub target: Ref,
    pub edit: EditKind,
    /// Node-grain guard (§5.1): compared against `blake3(target's full span
    /// bytes)[:16]` re-derived from the pre-batch state. `None` = unguarded (a
    /// legal wire frame — requiredness is the Go ratchet, §5.3).
    pub if_node_rev: Option<NodeRev>,
}

/// A batch splice request (contract §4.4 — `splice` is batch-only, one response
/// shape). Every target and guard resolves against the pre-batch state; targets
/// must be disjoint. There is no span field anywhere request-side (D-C1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceRequest {
    /// World-grain guard, checked first (§5.1) — a mismatch fails the whole
    /// batch (`root_mismatch` → resync). `None` = unguarded.
    pub if_root: Option<MerkleRoot>,
    pub edits: Vec<Edit>,
    /// The one engine-minted span edit riding inside the same batch.
    /// `None` for every caller-shaped batch.
    pub engine: Option<EngineEdit>,
}

/// Engine-minted span edit inside the batch — not resolved from a caller
/// [`Ref`]. Sole inhabitant: `meridian-lock`, whose fenced block the §2.1
/// grammar cannot address. No wire shape produces this, so clients cannot mint
/// one (D-C1). Validated with the planned edits (char-align, disjointness,
/// reparse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineEdit {
    /// The pre-batch byte span these bytes replace (empty span = an insert).
    pub span: ByteSpan,
    /// The replacement bytes, already canonical (the minter renders them).
    pub text: String,
}

/// A receipt append riding inside the sealed batch (§6.1, D-C3): the receipt
/// file's append position (its EOF) and the pre-rendered line bytes. Folded in
/// by the caller before validation, so the append commits in the same batch and
/// single root advance as the content edits. Model seals it, never renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptAppend {
    pub span: ByteSpan,
    pub text: String,
}

/// One validated edit: the exact pre-batch byte span to replace and the
/// replacement text — the write instruction `fs` executes. Spans index the
/// pre-batch bytes and the batch's edits are disjoint, so `fs` applies them in
/// one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedEdit {
    pub span: ByteSpan,
    pub text: String,
    /// Batch-order origin: which request edit this sealed edit came from
    /// (§4.4 armed↔request alignment — the armed-fact builder reads it back
    /// to locate a birth's landed bytes). The engine-minted pin edit, when
    /// present, indexes one past the caller's edits.
    pub index: usize,
}

/// The validation verdict for a batch (contract §5.2 failure split + §4.4 batch
/// laws). `Validated` is the capability token `fs` demands; every other variant
/// is a typed refusal the dispatch boundary maps to its wire error frame. Only
/// the first failing check (in validation order) is returned — matching the
/// single-error response shape of the §5.2 worked frames.
#[derive(Debug, Clone, PartialEq)]
pub enum SpliceVerdict {
    /// All guards passed; the sealed batch is ready for `fs`.
    Validated(ValidatedBatch),
    /// `if_root` failed (world-grain, checked first) — the whole batch is
    /// refused, recovery `resync` (§5.1).
    RootMismatch {
        expected: MerkleRoot,
        actual: MerkleRoot,
    },
    /// A target ref did not resolve → `ref_not_found` (refresh, §4.5).
    RefNotFound,
    /// A target ref was ambiguous → `ambiguous_ref` (§2.1); the candidate
    /// targets ride along.
    Ambiguous(Vec<Target>),
    /// `if_node_rev` failed → `cas_mismatch` (refresh, §5.2). The retryable
    /// one: re-`cat`, re-derive, splice again.
    CasMismatch { expected: NodeRev, actual: NodeRev },
    /// Guard passed and `old` was absent → `no_match` (fix, §5.2). `matches` is
    /// 0 (carried for wire-frame parity).
    NoMatch { matches: usize },
    /// `old` occurred 2+ times → `not_unique{matches}` (fix, §5.2).
    NotUnique { matches: usize },
    /// Two edits' replaced regions are not disjoint → `bad_request{overlap}`
    /// (§4.4 region grain). `edits` are the offending pair's batch-order
    /// indices (the engine-minted edit, when present, indexes one past the
    /// caller's edits); `spans` are their replaced regions.
    Overlap {
        edits: Vec<usize>,
        spans: Vec<ByteSpan>,
    },
    /// The post-apply reparse loses containment →
    /// `would_corrupt{containment_lost}` (§4.4). `lost` = the hpath chains of
    /// sections destroyed outside the edited regions (byte-disjoint from every
    /// replaced region, yet gone after reparse: corrupted, not rewritten).
    /// `cause` is what the reparse MEASURED, and is `None` when the lost
    /// sections do not share one — the remedy a face teaches computes from it,
    /// so an unmeasured cause must teach nothing rather than guess.
    WouldCorrupt {
        lost: Vec<Vec<String>>,
        cause: Option<CorruptCause>,
    },
    /// An edit wrote past the span it named →
    /// `would_corrupt{transition_unrepresentable}` (§4.4).
    /// §4.4 makes the target's span the region an edit rewrites and §1 excludes
    /// a leaf's line terminator from that span, so a `text` ending in a
    /// separator places bytes the node never covers. Those bytes cannot move
    /// `node_rev` (a function of the node's span bytes, node-rev-merkle-spec
    /// §2), so the armed transition would be a lie and `if_node_rev` would
    /// compare a constant. `target` is the offending edit's own ref.
    TransitionUnrepresentable { target: Ref },
    /// A replaced region would split a multi-byte UTF-8 character →
    /// `bad_request` (§1 write-side multibyte refusal). Unreachable through the
    /// public `match`/`put` API — valid-UTF-8 edits at char-aligned resolved
    /// spans are self-synchronizing — but retained so any mid-char region
    /// refuses loudly rather than corrupting bytes.
    MultibyteSplit,
}

/// WHY a byte-disjoint section stopped resolving, measured on the post-apply
/// reparse — never inferred from the edit text. The two causes want unlike
/// remedies, and one refusal that teaches the other's is a taught-recovery
/// loop: following it repairs nothing and the caller resends the same batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorruptCause {
    /// The heading line no longer parses as a heading at all — its text is not
    /// a heading of its own level anywhere in the reparse. The commonest source
    /// is `at:"end"` glue (raw byte concatenation, §4.4).
    HeadingDestroyed,
    /// The heading still parses at its own level, but its ancestry moved, so
    /// the hpath no longer resolves — a heading in the written text adopted the
    /// sections that follow it.
    Reparented,
}

/// Batch that passed validation. Only `model` mints: every field is private and
/// [`validate_batch`] is the one constructor. `fs` accepts only this type —
/// unvalidated batches cannot reach disk. Receipt rides inside (§6.1).
///
/// ```compile_fail
/// // The fields are private, so this fails to compile outside `model`.
/// let _ = model::ValidatedBatch { edits: Vec::new(), receipt: None };
/// ```
#[derive(Clone)]
pub struct ValidatedBatch {
    edits: Vec<ValidatedEdit>,
    receipt: Option<ReceiptAppend>,
    /// The post-batch document: `edits` applied to the validated pre-image,
    /// parsed once by [`validate_batch`] for its reparse guards. Nothing
    /// outside the mint writes `edits` or this, so the two always agree.
    after: Arc<Document>,
}

impl ValidatedBatch {
    /// The content edits, sorted by span start (disjoint — validated).
    #[must_use]
    pub fn edits(&self) -> &[ValidatedEdit] {
        &self.edits
    }

    /// The receipt append riding inside the same sealed commit, if the request
    /// named a receipt (§6.1).
    #[must_use]
    pub fn receipt(&self) -> Option<&ReceiptAppend> {
        self.receipt.as_ref()
    }
}

/// Equality is over the write instructions. The post-batch document is a
/// function of the pre-image and those edits, and `Document` has no equality.
impl PartialEq for ValidatedBatch {
    fn eq(&self, other: &Self) -> bool {
        self.edits == other.edits && self.receipt == other.receipt
    }
}

/// Prints the write instructions; the post-batch document is elided, so a
/// `{:?}` of a verdict stays the size of the batch.
impl std::fmt::Debug for ValidatedBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedBatch")
            .field("edits", &self.edits)
            .field("receipt", &self.receipt)
            .finish_non_exhaustive()
    }
}

/// Write-plane candidate — bytes about to land. Inner `Document` is private;
/// the only mint path is [`candidate_of_body`] / [`candidate_of_batch`], and
/// `fs` byte-landing primitives accept nothing else. Seal is compile-level:
///
/// ```compile_fail
/// // The field is private, so this fails to compile outside `model`.
/// let doc = model::build(String::new(), Vec::new());
/// let _ = model::CandidateDocument(doc);
/// ```
///
/// Access via [`CandidateDocument::document`] / [`raw`](CandidateDocument::raw) /
/// [`into_document`](CandidateDocument::into_document).
#[derive(Debug, Clone)]
pub struct CandidateDocument(Document);

impl CandidateDocument {
    /// The candidate document, borrowed.
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.0
    }

    /// The exact bytes this write is about to land.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.0.raw
    }

    /// The candidate document, taken.
    #[must_use]
    pub fn into_document(self) -> Document {
        self.0
    }
}

/// Mint the candidate for a whole-file write: parse `raw` — the exact bytes that
/// will reach disk — and stamp the document's own path.
#[must_use]
pub fn candidate_of_body(path: &str, raw: String) -> CandidateDocument {
    let mut doc = parse_and_build(raw);
    stamp_path(&mut doc, path);
    CandidateDocument(doc)
}

/// Mint the candidate a sealed batch produces: the post-batch document
/// [`validate_batch`] parsed for its reparse guards, with the document's own
/// path stamped. The batch's one reparse (§4.4) is the candidate's parse, so
/// the bytes every door-side judge reads are the bytes validation judged.
#[must_use]
pub fn candidate_of_batch(path: &str, sealed: &ValidatedBatch) -> CandidateDocument {
    let mut doc = Document::clone(&sealed.after);
    stamp_path(&mut doc, path);
    CandidateDocument(doc)
}

/// Parse `raw` and build its document, taking the bytes without a copy.
fn parse_and_build(raw: String) -> Document {
    let nodes = syntax::parse(&raw);
    build(raw, nodes)
}

/// Stamp a candidate's own path. `build` is I/O-free and leaves the path empty,
/// but the armed gate scopes its rules by that value, so an unstamped candidate
/// is invisible to every path-scoped convention.
fn stamp_path(doc: &mut Document, path: &str) {
    if let NodeKind::Document { path: p, .. } = &mut doc.root.kind {
        p.clear();
        p.push_str(path);
    }
}

/// Validate a batch splice against a live `Document` (contract §4.4/§5). The
/// order (§5.1): `if_root` first (world-grain, fails the whole batch), then per
/// edit resolve → CAS → match/put, then batch-wide disjointness and one
/// simulated reparse (`would_corrupt`). `live_root` is the caller's ambient
/// corpus root for the `if_root` comparison (`None` = not guarding the world
/// root, §5.3); `receipt` is a pre-rendered append that rides inside the sealed
/// batch. On success, mints the sealed [`ValidatedBatch`] — the only path to
/// `fs`.
#[must_use]
// SUPPRESSION, NOT A FIX (9eca88f7, 2026-08-10, authorized by fix/board 5d8bce96).
// This is 102 lines against a threshold of 100. Splitting corruption-detection
// code is the wrong change to make while `cargo test --workspace` is dark — it
// had not executed in CI since 2026-08-09T10:09:33Z, and this `-D warnings` lint
// was the last step standing between the repo and its test lane.
// REMOVE THIS ATTRIBUTE when whoever owns `crates/model` splits the §5.1 ordering
// into named steps with a green suite in front of them. The lint is stylistic;
// nothing here is suppressed for correctness.
#[allow(clippy::too_many_lines)]
pub fn validate_batch(
    doc: &Document,
    live_root: Option<&MerkleRoot>,
    batch: &SpliceRequest,
    receipt: Option<ReceiptAppend>,
) -> SpliceVerdict {
    // 1. World guard (§5.1): compared only when the client guarded and the
    // caller supplied the live root; a mismatch fails the whole batch.
    if let (Some(expected), Some(actual)) = (&batch.if_root, live_root)
        && expected != actual
    {
        return SpliceVerdict::RootMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        };
    }

    let raw = &doc.raw;

    // On a blockless document every `fm_key` upsert synthesizes fences, and
    // each plans against the same pre-batch bytes — so the batch's upserts
    // compose ONE block ([`FmBlockSynth`]): count them up front, position each
    // as it plans.
    let fm_synth_total = if find_frontmatter(&doc.root).is_none() {
        batch
            .edits
            .iter()
            .filter(|e| fm_upsert_key(e).is_some())
            .count()
    } else {
        0
    };
    let mut fm_synth_seen = 0usize;

    // 2. Per edit, in order: resolve → CAS → compute the replaced region. The
    // first failure (in edit order) is returned — the §5.2 single-error shape.
    let mut planned: Vec<PlannedEdit> = Vec::with_capacity(batch.edits.len());
    // The rev-on-change guard's inputs, index-aligned with the caller's edits:
    // each edit's own target and the pre-batch rev it resolved to. `None` for
    // the `fm_key` upsert door, whose before-rev is legitimately the empty
    // insertion point on a create — a move from nothing is a real transition.
    let mut guarded: Vec<Option<(Ref, NodeRev)>> = Vec::with_capacity(batch.edits.len());
    for edit in &batch.edits {
        // Upsert on an `fm_key` target plans before the resolve gate: the key
        // may not exist yet, and resolve would refuse it `RefNotFound`. CAS
        // compares the honest before-rev (§5.1) — the existing line's rev, or
        // the empty insertion point's rev for a create.
        if let (
            EditKind::Put {
                at: PutAt::Upsert,
                text: value,
            },
            Ref::FmKey(key),
        ) = (&edit.edit, &edit.target)
        {
            let synth = if fm_synth_total < 2 {
                FmBlockSynth::Whole
            } else {
                let pos = fm_synth_seen;
                fm_synth_seen += 1;
                if pos == 0 {
                    FmBlockSynth::Open
                } else if pos + 1 == fm_synth_total {
                    FmBlockSynth::Close
                } else {
                    FmBlockSynth::Mid
                }
            };
            let plan = plan_fm_upsert(doc, key, value, synth);
            if let Some(expected) = &edit.if_node_rev
                && *expected != plan.before_rev
            {
                return SpliceVerdict::CasMismatch {
                    expected: expected.clone(),
                    actual: plan.before_rev,
                };
            }
            if let Err(v) = guard_char_aligned(raw, &plan.region) {
                return v;
            }
            planned.push(PlannedEdit {
                region: plan.region,
                text: plan.text,
            });
            guarded.push(None);
            continue;
        }
        let resolved = match resolve_full(doc, &edit.target) {
            Ok(r) => r,
            Err(ResolveError::NotFound) => return SpliceVerdict::RefNotFound,
            Err(ResolveError::Ambiguous(c)) => return SpliceVerdict::Ambiguous(c),
        };
        // CAS (§5.1): blake3 of the target's full span bytes, already minted as
        // `node_rev`.
        if let Some(expected) = &edit.if_node_rev
            && *expected != resolved.node_rev
        {
            return SpliceVerdict::CasMismatch {
                expected: expected.clone(),
                actual: resolved.node_rev.clone(),
            };
        }
        let (region, text) = match &edit.edit {
            EditKind::Match { old, new } => match match_region(raw, &resolved.span, old) {
                Ok(region) => (region, new.clone()),
                Err(v) => return v,
            },
            EditKind::Put { at, text } => {
                let region = match at {
                    // Upsert on a non-`fm_key` target degrades to `all` (the
                    // dispatch write path refuses it before it reaches here).
                    PutAt::All | PutAt::Upsert => resolved.span.clone(),
                    PutAt::Content => resolved.content_span.clone(),
                    PutAt::End => resolved.span.end..resolved.span.end,
                };
                (region, text.clone())
            }
            // The identity shape (§ A.6.6): the grain span plus its terminator,
            // replaced by nothing. Resolve ran above, so an absent key already
            // refused `ref_not_found` — removal is not idempotent, so a typo'd
            // key and a finished job never return the same frame.
            EditKind::Remove => (fm_remove_region(doc, &resolved.span), String::new()),
        };
        // Write-side multibyte guarantor (§1): the replaced region must fall on
        // char boundaries.
        if let Err(v) = guard_char_aligned(raw, &region) {
            return v;
        }
        planned.push(PlannedEdit { region, text });
        // The write-past-its-span guard asks "did the node you named receive
        // the bytes?" — a question a REMOVAL has no answer to, because it names
        // a node it means to end. Left armed it would misfire on exactly one
        // shape: a SHADOWED duplicate whose two lines are byte-identical
        // (§ A.6.3a — `fm_key` addresses the first occurrence). Striking the
        // first leaves an identical-bytes node at the same address, so the
        // guard reads "rev did not move" and refuses a removal that landed
        // correctly. Same premise-exemption the armed-facts door makes, and
        // the same precedent: the `fm_key` upsert door pushes `None` here too.
        guarded.push(match &edit.edit {
            EditKind::Remove => None,
            _ => Some((edit.target.clone(), resolved.node_rev.clone())),
        });
    }

    // 2b. The engine-minted span edit joins the planned set after the caller's
    // edits, before every batch-wide rung.
    if let Some(engine) = &batch.engine {
        match plan_engine_edit(raw, engine) {
            Ok(planned_engine) => planned.push(planned_engine),
            Err(v) => return v,
        }
    }

    // 3. Disjointness, in two grains. The region grain (§4.4) is the general
    // law; the `fm_key` upsert door needs a target grain in front of it,
    // because its two arms plan unlike regions for the same collision and only
    // one of them is visible to a region check.
    //
    // 3a. One key, one upsert. Two upserts of the same key are the same node
    // twice — but when the key is ABSENT both plan the SAME zero-width insert
    // at the block's first-key offset, and zero-width regions at one byte
    // satisfy `a.end <= b.start`, so `first_overlap` reads them disjoint and
    // the key lands TWICE. An EXISTING key plans two identical non-empty
    // regions and refuses. This rung runs first so both arms refuse under ONE
    // law: the verdict cannot depend on whether the key existed before the
    // write. Scoped to the upsert door on purpose — two `match` edits on
    // disjoint bytes of one key line are a legal composition, same as any
    // nested target.
    //
    // REFUSE, never dedupe: the last-writer-wins reading picks a winner the
    // caller never named, and § A.3's first-occurrence model cannot represent
    // one key twice anyway. Same call the lock plane already makes for a
    // `properties` selector naming one key twice (`lock::…::DuplicateSelectorKey`,
    // R4 18a.2) — one law across the planes, not a second opinion.
    let fm_upsert_targets: Vec<Option<&str>> = batch.edits.iter().map(fm_upsert_key).collect();
    if let Some((edits, spans)) = first_duplicate_fm_upsert(&fm_upsert_targets, &planned) {
        return SpliceVerdict::Overlap { edits, spans };
    }

    // 3b. Region grain: the replaced regions must not overlap. Targets may
    // nest — an append to a child and an append under its parent rewrite
    // different bytes and compose legally.
    if let Some((edits, spans)) = first_overlap(&planned) {
        return SpliceVerdict::Overlap { edits, spans };
    }

    // 4. One simulated reparse (§4.4), shared by both post-reparse guards — the
    // one-reparse law is why they take the built document rather than each
    // building their own.
    let new_doc = parse_and_build(apply_regions(raw, &planned));

    // 4a. A post-apply parse that loses containment refuses `would_corrupt`.
    if let Some((lost, cause)) = would_corrupt(doc, &planned, &new_doc) {
        return SpliceVerdict::WouldCorrupt { lost, cause };
    }

    // 4b. An edit must write INSIDE the span it named (§4.4 with
    // node-rev-merkle-spec §2). A leaf's span excludes its line
    // terminator (§1, and §4.4 for `fm_key`), so its extent ends there and a
    // `text` carrying a separator writes a byte the node never covers. Those
    // bytes cannot change the node's bytes, so `node_rev` cannot move and
    // `if_node_rev` would guard a constant — two callers holding the same rev
    // both write, both succeed, and neither is told.
    if let Some(target) = first_write_past_its_span(raw, &planned, &new_doc, &guarded) {
        return SpliceVerdict::TransitionUnrepresentable { target };
    }

    // Mint the sealed batch — edits in pre-batch offset order, each stamped
    // with its batch-order origin (the sort is stable, so same-point inserts
    // keep request order and the stamp survives it). The key is (start, end) —
    // the same order [`first_overlap`] judged disjointness under — so a
    // zero-width insert at a replaced region's start byte applies BEFORE that
    // region; `fs::apply_spans` is a single cursor pass and trusts this order.
    let mut edits: Vec<ValidatedEdit> = planned
        .into_iter()
        .enumerate()
        .map(|(index, p)| ValidatedEdit {
            span: p.region,
            text: p.text,
            index,
        })
        .collect();
    edits.sort_by_key(|e| (e.span.start, e.span.end));
    SpliceVerdict::Validated(ValidatedBatch {
        edits,
        receipt,
        after: Arc::new(new_doc),
    })
}

/// A resolved-and-planned edit: the replaced byte region (the §4.4
/// disjointness grain) and the replacement text.
struct PlannedEdit {
    region: ByteSpan,
    text: String,
}

/// Locate the exactly-one occurrence of `old` within the target's full span
/// bytes (§4.4), returning the absolute replaced region. `str`-level matching is
/// char-aligned by construction (a valid-UTF-8 needle in a valid-UTF-8 haystack
/// is self-synchronizing), so a byte count == char-aligned occurrence count.
///
/// # Errors
/// [`SpliceVerdict::NoMatch`] (count 0) or [`SpliceVerdict::NotUnique`] (2+).
fn match_region(raw: &str, span: &ByteSpan, old: &str) -> Result<ByteSpan, SpliceVerdict> {
    let hay = &raw[span.clone()];
    let mut hits = hay.match_indices(old);
    let Some((first, _)) = hits.next() else {
        return Err(SpliceVerdict::NoMatch { matches: 0 });
    };
    // Non-overlapping, left→right: 1 + the count over the remaining tail.
    let count = 1 + hay[first + old.len()..].matches(old).count();
    if count > 1 {
        return Err(SpliceVerdict::NotUnique { matches: count });
    }
    let start = span.start + first;
    Ok(start..start + old.len())
}

/// The write-side multibyte guarantor (§1): both ends of a replaced region must
/// be UTF-8 char boundaries, else the splice would split a multi-byte character.
///
/// # Errors
/// [`SpliceVerdict::MultibyteSplit`] when either boundary lands mid-character.
fn guard_char_aligned(raw: &str, region: &ByteSpan) -> Result<(), SpliceVerdict> {
    if raw.is_char_boundary(region.start) && raw.is_char_boundary(region.end) {
        Ok(())
    } else {
        Err(SpliceVerdict::MultibyteSplit)
    }
}

/// Plan the one [`EngineEdit`]: its span is its address, so nothing resolves.
/// An out-of-range span is still refused by the char-alignment guarantor
/// (`is_char_boundary` is false past the end), so a mis-minted span can never
/// splice into invented bytes.
fn plan_engine_edit(raw: &str, engine: &EngineEdit) -> Result<PlannedEdit, SpliceVerdict> {
    guard_char_aligned(raw, &engine.span)?;
    Ok(PlannedEdit {
        region: engine.span.clone(),
        text: engine.text.clone(),
    })
}

/// The first pair of non-disjoint replaced regions (§4.4 region grain), or
/// `None`, as (batch-order indices, regions). Containment of a non-empty
/// region counts as overlap. Touching boundaries (`[a,b)` then `[b,c)`) and
/// zero-width regions at a shared byte are disjoint — same-point inserts
/// apply in request order ([`ValidatedBatch`]'s stable sort).
/// The frontmatter key an edit upserts, or `None` when the edit is not an
/// `fm_key` upsert. That door is the only one whose collision the region grain
/// cannot see (rung 3a); every other `fm_key` shape plans a real span.
fn fm_upsert_key(edit: &Edit) -> Option<&str> {
    match (&edit.edit, &edit.target) {
        (
            EditKind::Put {
                at: PutAt::Upsert, ..
            },
            Ref::FmKey(key),
        ) => Some(key.as_str()),
        _ => None,
    }
}

/// The first pair of edits that upsert the SAME frontmatter key, in batch
/// order, with the regions each planned — the target-grain half of §4.4
/// disjointness (rung 3a). `fm_upsert_targets` is index-aligned with the
/// caller's edits (`None` for every edit that is not an `fm_key` upsert), and
/// the caller's edits are `planned`'s first entries in the same order, so the
/// indices reported are batch-order indices the caller can read back.
/// `None` when every `fm_key` upsert in the batch names a distinct key.
fn first_duplicate_fm_upsert(
    fm_upsert_targets: &[Option<&str>],
    planned: &[PlannedEdit],
) -> Option<(Vec<usize>, Vec<ByteSpan>)> {
    for (i, target) in fm_upsert_targets.iter().enumerate() {
        let Some(key) = target else { continue };
        if let Some(first) = fm_upsert_targets[..i]
            .iter()
            .position(|earlier| *earlier == Some(*key))
        {
            return Some((
                vec![first, i],
                vec![planned[first].region.clone(), planned[i].region.clone()],
            ));
        }
    }
    None
}

fn first_overlap(planned: &[PlannedEdit]) -> Option<(Vec<usize>, Vec<ByteSpan>)> {
    let mut idx: Vec<usize> = (0..planned.len()).collect();
    // (start, end) key: at a shared start byte the zero-width insert sorts
    // before the non-empty region, so a boundary insert reads disjoint
    // regardless of batch order — the verdict must be order-independent.
    idx.sort_by_key(|&i| (planned[i].region.start, planned[i].region.end));
    for w in idx.windows(2) {
        let (a, b) = (&planned[w[0]].region, &planned[w[1]].region);
        // sorted by start: overlap iff a extends past b's start. Zero-width
        // regions at one byte satisfy `a.end <= b.start` and read disjoint.
        if a.end > b.start {
            return Some((vec![w[0], w[1]], vec![a.clone(), b.clone()]));
        }
    }
    None
}

/// Apply the planned edits to the raw bytes and reparse; report the hpath chains
/// of any pre-batch section that was byte-disjoint from every replaced region
/// yet no longer resolves — containment lost (§4.4 `would_corrupt`). A section
/// inside an edited region is legitimately rewritten; one outside every edit
/// whose heading a neighbouring edit destroyed (e.g. a separator-less
/// `at:"end"`) is corruption. `None` when containment holds.
/// The cause rides along: it is measured on the same reparse, per lost section,
/// and reported only when every lost section agrees on it.
fn would_corrupt(
    doc: &Document,
    planned: &[PlannedEdit],
    new_doc: &Document,
) -> Option<(Vec<Vec<String>>, Option<CorruptCause>)> {
    let mut lost: Vec<(Vec<String>, CorruptCause)> = Vec::new();
    collect_lost(&doc.root, planned, new_doc, &mut lost);
    if lost.is_empty() {
        return None;
    }
    let first = lost[0].1;
    let cause = lost.iter().all(|(_, c)| *c == first).then_some(first);
    Some((lost.into_iter().map(|(h, _)| h).collect(), cause))
}

/// The first caller edit that changed bytes yet left its own target's
/// `node_rev` standing still, as that edit's ref — the write-past-the-named-span
/// guard (node-rev-merkle-spec §2 with §4.4). `None` when
/// every byte-changing edit moved the rev of the node it named.
///
/// **The test is the UNMOVED REV, and containment is its explanation rather
/// than its predicate — the two are NOT equivalent.** A write may place some
/// bytes outside its target and still move that target's rev (an `at:"end"`
/// section append whose text opens a sibling heading shrinks the section and
/// grows it by the separator): the transition is then truthful, the guard is
/// live, and nothing is owed. What cannot stand is a changed file over a rev
/// that did not move — then the node never received the bytes at all,
/// `if_node_rev` compares a constant, and two callers holding that rev both
/// write, both succeed, and neither is told.
///
/// **Keyed on the mechanism, never on the `at:` scope**, and that bound is
/// measured: the escape is reachable through `at:"end"`, `at:"all"`,
/// `at:"content"` AND `match` — and `match` is not an `at:` scope at all, so a
/// guard enumerating scopes misses it by construction. A leaf's span excludes
/// its line terminator (§1), so its extent ENDS there and a `text` carrying a
/// separator writes a byte the node never covers.
///
/// An edit whose text equals the bytes it replaces is skipped: it is a lawful
/// no-op and its rev standing still is the truth. A target that stopped
/// resolving is NOT this guard's finding — that is the `target_identity` death,
/// measured at the door that arms the facts.
fn first_write_past_its_span(
    raw: &str,
    planned: &[PlannedEdit],
    new_doc: &Document,
    guarded: &[Option<(Ref, NodeRev)>],
) -> Option<Ref> {
    for (i, slot) in guarded.iter().enumerate() {
        let Some((target, before_rev)) = slot else {
            continue;
        };
        let plan = &planned[i];
        // A put whose text equals the bytes it replaces changes nothing, so its
        // rev standing still is the TRUTH rather than a misreport.
        if raw[plan.region.clone()] == *plan.text {
            continue;
        }
        let Ok(after) = resolve_full(new_doc, target) else {
            continue;
        };
        if after.node_rev == *before_rev {
            return Some(target.clone());
        }
    }
    None
}

/// Recurse the pre-batch tree; for each `Section` byte-disjoint from every
/// replaced region, require its hpath to still resolve post-reparse.
fn collect_lost(
    node: &Node,
    planned: &[PlannedEdit],
    new_doc: &Document,
    lost: &mut Vec<(Vec<String>, CorruptCause)>,
) {
    if let NodeKind::Section {
        heading_text,
        level,
    } = &node.kind
    {
        let disjoint = planned
            .iter()
            .all(|p| region_disjoint(&node.span, &p.region));
        if disjoint && let Some(hpath) = &node.hpath {
            let segs: Vec<HpathSeg> = hpath
                .iter()
                .map(|h| HpathSeg {
                    h: h.to_string(),
                    n: None,
                })
                .collect();
            // Containment is lost only when the section vanished entirely
            // (`NotFound`). A duplicate heading resolves `Ambiguous` — the
            // section still exists — so a stray duplicate must not poison every
            // byte-disjoint write to the file (refuse-ambiguous-only).
            if matches!(
                resolve_full(new_doc, &Ref::Hpath(segs)),
                Err(ResolveError::NotFound)
            ) {
                // The cause is READ OFF the reparse, never inferred from the
                // edit text: the heading either still parses at its own level
                // somewhere (its ancestry moved) or it stopped being a heading.
                let cause = if heading_survives(&new_doc.root, heading_text, *level) {
                    CorruptCause::Reparented
                } else {
                    CorruptCause::HeadingDestroyed
                };
                lost.push((hpath.iter().map(ToString::to_string).collect(), cause));
            }
        }
    }
    for c in &node.children {
        collect_lost(c, planned, new_doc, lost);
    }
}

/// Does a section with this heading text and level exist anywhere in the
/// post-reparse tree? Identity-at-its-own-level, ancestry ignored — that is
/// exactly the difference between a reparented section and a destroyed one.
fn heading_survives(node: &Node, text: &str, level: u8) -> bool {
    if let NodeKind::Section {
        heading_text,
        level: l,
    } = &node.kind
        && heading_text == text
        && *l == level
    {
        return true;
    }
    node.children
        .iter()
        .any(|c| heading_survives(c, text, level))
}

/// Two byte ranges are disjoint (touching boundaries and zero-width inserts at a
/// boundary count as disjoint).
fn region_disjoint(a: &ByteSpan, b: &ByteSpan) -> bool {
    a.end <= b.start || b.end <= a.start
}

/// Rebuild the raw string with each planned region replaced by its text
/// (regions are disjoint — validated), copying the unedited gaps verbatim.
///
/// Sorted by (start, end), the order [`first_overlap`] validated under: a
/// zero-width insert at a replaced region's start byte is disjoint from it but
/// must apply first — sorted by start alone the replace could come first and
/// move the cursor past the insert (`raw[16..4]`, the 2026-08-22 exit-101 on a
/// run-plane `set_field` of an existing key then a new key).
fn apply_regions(raw: &str, planned: &[PlannedEdit]) -> String {
    let mut regions: Vec<&PlannedEdit> = planned.iter().collect();
    regions.sort_by_key(|p| (p.region.start, p.region.end));
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0;
    for p in regions {
        out.push_str(&raw[cursor..p.region.start]);
        out.push_str(&p.text);
        cursor = p.region.end;
    }
    out.push_str(&raw[cursor..]);
    out
}

// integrity + corpus index

/// Corpus Merkle root over the hash domain (contract §12.2), as prefixed `Root`
/// token (§12.3). `files` = domain-filtered vault paths + **raw bytes** (leaf =
/// raw hash; parse tree plays no part). Membership is `fs`'s call.
///
/// **Names are raw bytes** (merkle-spec §4/§9 name truthfulness): the path is
/// anything byte-viewable — `&str` (its UTF-8 bytes, identity), `&[u8]` (the
/// exact on-disk `OsStr` bytes). `/` is the segment separator; every other
/// byte, valid UTF-8 or not, is a name byte. Distinct names are distinct
/// leaves by construction — no decode, so no decode can collapse them.
///
/// `version` = domain prefix counter (`0`⇒`b3:`, `1`⇒`b3a:`, …) so domain-rule
/// bumps cannot silently match. Plain integer keeps `model` fs-blind.
///
/// Encoding (§12.2): leaf `blake3(raw)` 32 B; interior `blake3` over children
/// sorted by name bytes, each `uleb128(len)‖name‖type(0x00/0x01)‖hash32`; empty
/// dirs pruned; workspace root name not hashed.
#[must_use]
pub fn merkle_root<N: AsRef<[u8]>>(files: &[(N, &[u8])], version: u32) -> MerkleRoot {
    let leaves: Vec<(&[u8], [u8; 32])> = files
        .iter()
        .map(|(path, bytes)| (path.as_ref(), leaf_digest(bytes)))
        .collect();
    merkle_root_of_leaves(&leaves, version)
}

/// The §12.2 leaf: `blake3(raw)`. The ONE definition, so a caller that has
/// already hashed a file's bytes can hand the digest to
/// [`merkle_root_of_leaves`] instead of the bytes and get the same root by
/// construction rather than by a second implementation agreeing.
#[must_use]
pub fn leaf_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// [`merkle_root`] over leaves that are ALREADY hashed — the same tree, the
/// same encoding, the same root.
///
/// This exists because the daemon re-derives the corpus root far more often
/// than the corpus changes: a currency check that reuses the leaf digest of
/// every unmoved file reads no bytes and copies none, while a file whose stat
/// identity moved is re-read and re-hashed through [`leaf_digest`]. The fold
/// cannot drift from [`merkle_root`]'s, because that function is now this
/// function with a hashing step in front of it.
///
/// `version` and the encoding are exactly [`merkle_root`]'s.
#[must_use]
pub fn merkle_root_of_leaves<N: AsRef<[u8]>>(leaves: &[(N, [u8; 32])], version: u32) -> MerkleRoot {
    let mut tree = MerkleDir::default();
    for (path, digest) in leaves {
        tree.insert(path.as_ref(), *digest);
    }
    // Law-1 identity: this fold IS the flat interior encoding, and the
    // interim served-token law (merged plan §6 step 3) keeps every served
    // token old-law until the cutover. [`RootVersion::token`] owns the
    // spelling.
    RootVersion::law1(version).token(tree.fold())
}

/// A directory in the merkle tree — named entries, each a file (its §12.2 leaf
/// digest) or a subdirectory. Names are **raw bytes** (spec §4/§9): the tree
/// never decodes them, so a name that is not valid UTF-8 keeps its identity.
///
/// The file arm holds the 32-byte digest rather than the raw bytes: the fold
/// only ever needed `blake3(raw)`, and keeping the bytes meant every root
/// derivation copied the whole corpus into the tree before hashing it.
#[derive(Default)]
struct MerkleDir {
    entries: BTreeMap<Vec<u8>, MerkleEntry>,
}

enum MerkleEntry {
    File([u8; 32]),
    Dir(MerkleDir),
}

impl MerkleDir {
    /// Insert one file at its `/`-split path (last write wins on a duplicate
    /// path). Empty segments are dropped; a collision between a file and a
    /// directory at one name is ignored in BOTH directions — a path under an
    /// existing file prefix, and a file at a name holding an existing
    /// directory — because a hash domain never mixes a file and a directory
    /// at one name, and neither side may silently destroy the other.
    /// Splitting on the byte `0x2F` is exact: UTF-8 continuation bytes are
    /// ≥ `0x80`, so no multi-byte sequence can hide a `/`.
    fn insert(&mut self, path: &[u8], digest: [u8; 32]) {
        let segs: Vec<&[u8]> = path
            .split(|b| *b == b'/')
            .filter(|s| !s.is_empty())
            .collect();
        let Some((file_name, dirs)) = segs.split_last() else {
            return;
        };
        let mut dir = self;
        for seg in dirs {
            let entry = dir
                .entries
                .entry(seg.to_vec())
                .or_insert_with(|| MerkleEntry::Dir(MerkleDir::default()));
            match entry {
                MerkleEntry::Dir(sub) => dir = sub,
                MerkleEntry::File(_) => return,
            }
        }
        match dir.entries.entry(file_name.to_vec()) {
            btree_map::Entry::Occupied(mut slot) => {
                if let MerkleEntry::File(existing) = slot.get_mut() {
                    *existing = digest;
                }
            }
            btree_map::Entry::Vacant(slot) => {
                slot.insert(MerkleEntry::File(digest));
            }
        }
    }

    /// Fold this directory to its 32-byte node hash (§12.2): children ordered by
    /// raw name bytes (the map's key order — `Vec<u8>` sorts bytewise), encoded
    /// `uleb128(len) ‖ name ‖ type ‖ hash32`, then `blake3` of the buffer.
    /// Empty subdirs contribute nothing.
    fn fold(&self) -> [u8; 32] {
        let mut enc: Vec<u8> = Vec::new();
        for (name, entry) in &self.entries {
            let (is_dir, hash) = match entry {
                MerkleEntry::File(digest) => (false, *digest),
                MerkleEntry::Dir(dir) if !dir.entries.is_empty() => (true, dir.fold()),
                MerkleEntry::Dir(_) => continue, // empty dir pruned (§12.2)
            };
            write_uleb128(&mut enc, name.len());
            enc.extend_from_slice(name);
            enc.push(u8::from(is_dir));
            enc.extend_from_slice(&hash);
        }
        *blake3::hash(&enc).as_bytes()
    }
}

/// One member of the `.base` projection's staleness witness: its
/// workspace-relative path and the §12.2 leaf of its bytes — `None` when the
/// walk SAW the member but could not read it (`base-projection.md` §4.4).
///
/// The two states are distinct in [`base_fold`] on purpose: an unreadable
/// member and a deleted one must never fold alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseMemberLeaf<'a> {
    /// Workspace-relative on-disk spelling (`base-projection.md` §3).
    pub path: &'a str,
    /// [`leaf_digest`] of the member's bytes; `None` = seen, unreadable.
    pub leaf: Option<[u8; 32]>,
}

/// The `bf:` staleness witness over a `.base` member set
/// (`base-projection.md` §6.2).
///
/// `bf:` + lowercase hex of blake3 over the members sorted by path byte order,
/// each contributing `uleb128(len(path)) ‖ path ‖ type ‖ leaf32` — `type` is
/// `0x00` with the member's leaf, and `0x01` with a ZERO leaf when the member
/// was seen but unreadable (§6.2 amendment 2026-08-15). Zero members fold the
/// empty sequence.
///
/// **Not an attestation and not a fingerprint.** It is compared only against a
/// re-walk of the same workspace in the same face, so §12.3's domain-version
/// laddering has no job here and the `bf:` prefix never advances. It shares no
/// prefix space with a `b3…:` root by construction, so the two can never
/// compare equal.
///
/// It lives here, beside [`merkle_root_of_leaves`], because this crate owns the
/// leaf and varint law — a second spelling of one encoding drifts silently.
#[must_use]
pub fn base_fold(members: &[BaseMemberLeaf<'_>]) -> String {
    let mut sorted: Vec<&BaseMemberLeaf<'_>> = members.iter().collect();
    sorted.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let mut enc: Vec<u8> = Vec::new();
    for member in sorted {
        let name = member.path.as_bytes();
        write_uleb128(&mut enc, name.len());
        enc.extend_from_slice(name);
        // 0x00 carries a real leaf; 0x01 says "seen, unreadable" and the 32
        // zero bytes beside it are a slot filler, never a content claim.
        enc.push(u8::from(member.leaf.is_none()));
        enc.extend_from_slice(&member.leaf.unwrap_or([0u8; 32]));
    }
    format!("bf:{}", blake3::hash(&enc).to_hex())
}

/// Unsigned LEB128 (the §12.2 varint): low 7 bits per byte, high bit = "more".
fn write_uleb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let byte = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

/// The §12.3 `Root`-token prefix for a domain `version`: `0` ⇒ `b3:`,
/// `1` ⇒ `b3a:`, `26` ⇒ `b3z:`, `27` ⇒ `b3aa:` — `b3` followed by a bijective
/// base-26 suffix (`a` = 1, no zero digit), advancing on each domain-rule
/// change so cross-domain roots never collide in the token space.
fn root_prefix(version: u32) -> String {
    let mut n = version;
    let mut suffix = String::new();
    while n > 0 {
        n -= 1;
        suffix.push(char::from(b'a' + u8::try_from(n % 26).unwrap_or(0)));
        n /= 26;
    }
    let suffix: String = suffix.chars().rev().collect();
    format!("b3{suffix}:")
}

// §4.2.5 two-dimensional version identity (pre-cutover blocker B-02)
// ---------------------------------------------------------------------------

/// Merkle hash-law 1 — the flat interior encoding (merkle-spec §4.1, retiring
/// at the cutover).
pub const HASH_LAW_FLAT: u32 = 1;
/// Merkle hash-law 2 — the fixed-256 radix child map (merkle-spec §4.2).
pub const HASH_LAW_RADIX: u32 = 2;

/// Two-dimensional version identity of a `Root`-family token (merkle-spec
/// §4.2.5, blocker B-02): the hash-law version is a dimension of its own,
/// ORTHOGONAL to the §12.3 workspace-domain version. Fields are public so
/// each dimension is independently comparable.
///
/// On the wire both dimensions ride ONE §12.3 prefix ladder: every rule
/// change — a domain-rule edit OR a hash-law cutover — advances the prefix by
/// exactly one (wire-contract §12.3, "hash-law retirement rides the same
/// ladder"), so old tokens never silently compare equal.
/// [`Self::ladder_position`] is that linearization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootVersion {
    /// The interior-encoding law that minted the value: [`HASH_LAW_FLAT`] or
    /// [`HASH_LAW_RADIX`]; a future law N is N. Laws are sequential — each
    /// cutover advances this by one.
    pub hash_law: u32,
    /// The §12.3 workspace-domain version (`meridian/domain.md` `version:`).
    pub domain: u32,
}

impl RootVersion {
    /// The law-1 (flat interior) identity at `domain`.
    #[must_use]
    pub const fn law1(domain: u32) -> Self {
        RootVersion {
            hash_law: HASH_LAW_FLAT,
            domain,
        }
    }

    /// The law-2 (radix-256) identity at `domain`.
    #[must_use]
    pub const fn law2(domain: u32) -> Self {
        RootVersion {
            hash_law: HASH_LAW_RADIX,
            domain,
        }
    }

    /// The §12.3 ladder position: `domain + (hash_law − 1)`. Within one
    /// workspace's monotone history every (law, domain) pair it ever served
    /// holds a distinct position — a domain bump and a cutover each advance
    /// the same ladder by one — and therefore a distinct prefix.
    #[must_use]
    pub const fn ladder_position(self) -> u32 {
        self.domain + (self.hash_law - 1)
    }

    /// The token prefix this identity mints under (`b3:`, `b3a:`, …).
    #[must_use]
    pub fn prefix(self) -> String {
        root_prefix(self.ladder_position())
    }

    /// Mint the `Root`-family token of a 32-byte value under this identity —
    /// the workspace fingerprint, a directory value, or a file-leaf value:
    /// one token grammar at every scope (wire-contract §5.4/§12.3). A leaf
    /// value SURVIVES the cutover but its token RE-SPELLS under the new
    /// prefix (merkle-spec §4.2.5), so the same hex never compares equal
    /// across identities.
    #[must_use]
    pub fn token(self, value: [u8; 32]) -> MerkleRoot {
        MerkleRoot(format!(
            "{}{}",
            self.prefix(),
            blake3::Hash::from_bytes(value).to_hex()
        ))
    }
}

/// A grammar-parsed `Root`-family token: its §12.3 ladder position and its
/// digest. Parse is history-agnostic — which (law, domain) pair the position
/// spells, and whether that family still serves, is
/// [`ServingVersion::classify`]'s question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedRoot<'a> {
    /// The ladder position the prefix spells (`b3:` ⇒ 0, `b3a:` ⇒ 1, …).
    pub position: u32,
    /// The 64 lowercase hex of the 32-byte value.
    pub digest: &'a str,
}

/// Grammar-only parse of a `Root`-family token — the exact inverse of
/// [`RootVersion::token`]'s spelling: `b3` + bijective base-26 suffix + `:` +
/// 64 lowercase hex. `None` = not a root token: the reserved `absent` value
/// (an existence premise, no fold — §5.4), an `fp1.…` fingerprint-plane
/// token, a bare 16-hex `node_rev`, a `bf:` base fold, or any other spelling.
#[must_use]
pub fn parse_root(s: &str) -> Option<ParsedRoot<'_>> {
    let rest = s.strip_prefix("b3")?;
    let (suffix, digest) = rest.split_once(':')?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    // Inverse bijective base-26 (`a` = 1, no zero digit); checked, so a
    // suffix past `u32` refuses rather than wrapping into a live position.
    let mut position: u32 = 0;
    for b in suffix.bytes() {
        if !b.is_ascii_lowercase() {
            return None;
        }
        position = position
            .checked_mul(26)?
            .checked_add(u32::from(b - b'a') + 1)?;
    }
    Some(ParsedRoot { position, digest })
}

/// The classification of a HELD `Root`-family token against the serving
/// identity — the §5.7 error split made mechanical. Three errors, three
/// facts, never flattened (wire-contract §5.7/§8.2/§12.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootTokenVerdict {
    /// Current family: same law, same domain — the only verdict that reaches
    /// a digest compare. An unequal digest there is the ordinary scoped
    /// `fingerprint_mismatch`: the premise moved.
    Current,
    /// Current law, older §12.3 domain version. The premise DID move — a
    /// domain-rule edit re-defined the domain — so this is the ordinary
    /// `fingerprint_mismatch` (delivered by token inequality: the prefixes
    /// differ by construction), NEVER a version refusal. Named apart from
    /// [`Self::Current`] so the two dimensions stay independently comparable.
    DomainMoved,
    /// KNOWN RETIRED hash-law family ⇒ `fingerprint_version_retired` with
    /// re-mint teaching — never `fingerprint_mismatch`, which would lie: the
    /// premise did not move, the LAW moved.
    Retired,
    /// UNKNOWN FUTURE family — a ladder position past everything this
    /// serving identity ever minted ⇒ `fingerprint_version_unsupported`,
    /// distinct from retired: "your token is past my law" and "the law moved
    /// past your token" demand different acts.
    UnsupportedFuture,
    /// Not a `Root`-family token at all ([`parse_root`] = `None`).
    Malformed,
}

/// The serving version identity of a workspace: which (hash-law, domain)
/// pair mints now, and where on the §12.3 ladder the serving law began. The
/// boundary is what splits, among positions below the current one, a retired
/// LAW (version refusal) from an older DOMAIN under the same law (ordinary
/// mismatch) — a bare position cannot say which fact moved.
///
/// Retirement begins ONLY at the cutover's no-return boundary (merkle-spec
/// §4.2.5, R1): under law 1 the boundary is 0, so
/// [`RootTokenVerdict::Retired`] is unreachable by construction — nothing
/// refuses retired before a cutover has happened. Boundary durability is the
/// cutover record's job (B-04), not this type's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServingVersion {
    /// The identity currently minting. Invariant:
    /// `law_boundary ≤ current.ladder_position()`.
    pub current: RootVersion,
    /// The ladder position at which `current.hash_law` began to serve — the
    /// cutover's no-return boundary; 0 for law 1 (no cutover has happened).
    pub law_boundary: u32,
}

impl ServingVersion {
    /// The pre-cutover serving identity: law 1 at `domain`, boundary 0.
    #[must_use]
    pub const fn law1(domain: u32) -> Self {
        ServingVersion {
            current: RootVersion::law1(domain),
            law_boundary: 0,
        }
    }

    /// The serving identity at the moment a law-2 cutover lands with the
    /// domain at `domain`: the boundary is the first law-2 position. Later
    /// domain bumps advance `current.domain` and leave the boundary put.
    #[must_use]
    pub const fn law2_cutover(domain: u32) -> Self {
        ServingVersion {
            current: RootVersion::law2(domain),
            law_boundary: RootVersion::law2(domain).ladder_position(),
        }
    }

    /// Classify a held token against this identity — the §5.7 split,
    /// mechanical. Token-value comparison stays the caller's (only
    /// [`RootTokenVerdict::Current`] reaches it).
    #[must_use]
    pub fn classify(&self, token: &str) -> RootTokenVerdict {
        let Some(parsed) = parse_root(token) else {
            return RootTokenVerdict::Malformed;
        };
        let current = self.current.ladder_position();
        if parsed.position > current {
            RootTokenVerdict::UnsupportedFuture
        } else if parsed.position < self.law_boundary {
            RootTokenVerdict::Retired
        } else if parsed.position == current {
            RootTokenVerdict::Current
        } else {
            RootTokenVerdict::DomainMoved
        }
    }

    /// The two-dimensional identity a held ladder position spells under this
    /// serving history: at or past the boundary it carries the serving law,
    /// below the boundary the law the cutover retired. `None` past the
    /// current position — an unknown future family has no decodable identity
    /// here. Exact for the laws in living memory (the serving law and, past a
    /// cutover, its predecessor): law 2 is the first cutover ever
    /// (merkle-spec §4.2), so no held token predates two laws.
    #[must_use]
    pub fn decode(&self, position: u32) -> Option<RootVersion> {
        if position > self.current.ladder_position() {
            return None;
        }
        let hash_law = if position >= self.law_boundary {
            self.current.hash_law
        } else {
            self.current.hash_law - 1
        };
        Some(RootVersion {
            hash_law,
            domain: position - (hash_law - 1),
        })
    }
}

type NameTable = GenerationMap<String, Candidates>;

/// Most names resolve to one path. Keep that path inline so the census
/// visits one shared allocation per page. A collision can be arbitrarily
/// large, so detaching an adjacent row must share the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Candidates {
    One(String),
    Many(Arc<Vec<String>>),
}

impl Candidates {
    fn as_slice(&self) -> &[String] {
        match self {
            Self::One(path) => std::slice::from_ref(path),
            Self::Many(paths) => paths,
        }
    }

    fn heap_bytes(&self, seen: &mut allocation::Seen) -> usize {
        match self {
            Self::One(path) => path.capacity(),
            Self::Many(paths) if seen.first(paths) => allocation::arc_bytes::<Vec<String>>()
                .saturating_add(allocation::strings_bytes(paths, paths.capacity())),
            Self::Many(_) => 0,
        }
    }

    fn isolated_heap_bytes(&self) -> usize {
        match self {
            Self::One(path) => path.capacity(),
            Self::Many(paths) => allocation::arc_bytes::<Vec<String>>()
                .saturating_add(allocation::strings_bytes(paths, paths.capacity())),
        }
    }

    fn shares_heap_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Many(a), Self::Many(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// The resident corpus name index — derived, disposable model state (law 2).
/// `query` and `policy` borrow it as a capability parameter; neither owns it.
///
/// Houses the vault name/alias index the walk plane's stage 1 needs
/// (`getFirstLinkpathDest` parity, contract §4.5): file basename → paths and
/// frontmatter alias → paths, both lowercased (stage 1 is case-insensitive),
/// plus optional normalized secondary-place prefixes declared in
/// [`DOMAIN_CONFIG_PATH`] whose candidates yield to any candidate outside them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CorpusIndex {
    by_basename: NameTable,
    by_alias: NameTable,
    secondary_prefixes: Option<Arc<Vec<String>>>,
}

impl CorpusIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declared secondary-place prefixes (each normalized with a trailing `/`,
    /// sorted and deduplicated). Candidates under any prefix here yield to a
    /// candidate outside all of them during stage-1 link/ref resolution.
    #[must_use]
    pub fn secondary_prefixes(&self) -> &[String] {
        self.secondary_prefixes
            .as_deref()
            .map_or(&[], Vec::as_slice)
    }

    /// Set the secondary-place prefixes for this index.
    pub fn set_secondary_prefixes(&mut self, prefixes: &[String]) {
        let normalized = normalize_secondary_prefixes(prefixes);
        if normalized.is_empty() {
            self.secondary_prefixes = None;
        } else if self.secondary_prefixes() != normalized.as_slice() {
            self.secondary_prefixes = Some(Arc::new(normalized));
        }
    }

    /// Return this index with the given secondary-place prefixes applied.
    #[must_use]
    pub fn with_secondary_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let normalized = normalize_secondary_prefixes(prefixes);
        self.secondary_prefixes = (!normalized.is_empty()).then(|| Arc::new(normalized));
        self
    }

    fn is_secondary(&self, path: &str) -> bool {
        self.secondary_prefixes
            .as_deref()
            .is_some_and(|prefixes| prefixes.iter().any(|p| path.starts_with(p.as_str())))
    }

    fn apply_secondary_yield<'a>(&self, raw: Cow<'a, [String]>) -> Cow<'a, [String]> {
        if raw.len() <= 1 || self.secondary_prefixes.is_none() {
            return raw;
        }
        if !raw.iter().any(|p| self.is_secondary(p)) {
            return raw;
        }
        if !raw.iter().any(|p| !self.is_secondary(p)) {
            return raw;
        }
        Cow::Owned(
            raw.iter()
                .filter(|p| !self.is_secondary(p))
                .cloned()
                .collect(),
        )
    }

    /// Lowercased name and alias keys whose stage-1 candidate set changes when
    /// `secondary:` moves from `old_secondary` to `new_secondary`.
    ///
    /// Only buckets with at least two candidates (`Candidates::Many`) whose
    /// surviving subset under `apply_secondary_yield` differs between
    /// `old_secondary` and `new_secondary` are emitted; single-candidate and
    /// homogeneous buckets are skipped so toggling `secondary:` on a large
    /// archive reprojects only colliding targets.
    #[must_use]
    pub fn secondary_toggle_affected_keys(
        &self,
        old_secondary: &[String],
        new_secondary: &[String],
    ) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        if old_secondary == new_secondary {
            return out;
        }
        let is_sec =
            |path: &str, prefixes: &[String]| prefixes.iter().any(|p| path.starts_with(p.as_str()));
        let mut check_table = |table: &NameTable| {
            for (key, candidates) in table {
                let Candidates::Many(paths) = candidates else {
                    continue;
                };
                if paths.len() <= 1 {
                    continue;
                }
                let old_any_sec = paths.iter().any(|p| is_sec(p, old_secondary));
                let old_mixed = old_any_sec && paths.iter().any(|p| !is_sec(p, old_secondary));
                let new_any_sec = paths.iter().any(|p| is_sec(p, new_secondary));
                let new_mixed = new_any_sec && paths.iter().any(|p| !is_sec(p, new_secondary));
                if !old_mixed && !new_mixed {
                    continue;
                }
                let changed = paths.iter().any(|p| {
                    let old_drop = old_mixed && is_sec(p, old_secondary);
                    let new_drop = new_mixed && is_sec(p, new_secondary);
                    old_drop != new_drop
                });
                if changed {
                    out.insert(key.clone());
                }
            }
        };
        check_table(&self.by_basename);
        check_table(&self.by_alias);
        out
    }

    fn secondary_isolated_heap_bytes(&self) -> usize {
        self.secondary_prefixes.as_ref().map_or(0, |prefixes| {
            allocation::arc_bytes::<Vec<String>>()
                .saturating_add(allocation::strings_bytes(prefixes, prefixes.capacity()))
        })
    }

    /// Heap owned by this index in isolation.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.by_basename
            .heap_bytes_isolated(String::capacity, Candidates::isolated_heap_bytes)
            .saturating_add(
                self.by_alias
                    .heap_bytes_isolated(String::capacity, Candidates::isolated_heap_bytes),
            )
            .saturating_add(self.secondary_isolated_heap_bytes())
    }

    /// Heap that this index adds beyond `prior` indexes (merkle-spec §6.4),
    /// matching [`Self::shared_heap_bytes`] byte-for-byte for incremental
    /// publishes (and falling back on bulk edits past the detached-leaf budget
    /// to cached leaf `subtree_bytes` as a conservative upper bound) in O(1)
    /// for cached subtrees and O(|touched| log N) across incremental
    /// generations.
    #[must_use]
    pub fn heap_bytes_delta(&self, prior: &[&Self]) -> usize {
        if prior.is_empty() {
            return self.heap_bytes();
        }
        let prior_basenames: Vec<&NameTable> = prior.iter().map(|idx| &idx.by_basename).collect();
        let prior_aliases: Vec<&NameTable> = prior.iter().map(|idx| &idx.by_alias).collect();
        let secondary_delta = match &self.secondary_prefixes {
            Some(prefixes)
                if !prior.iter().any(|p| {
                    p.secondary_prefixes
                        .as_ref()
                        .is_some_and(|other| Arc::ptr_eq(prefixes, other))
                }) =>
            {
                self.secondary_isolated_heap_bytes()
            }
            _ => 0,
        };
        self.by_basename
            .heap_bytes_delta(
                &prior_basenames,
                String::capacity,
                Candidates::isolated_heap_bytes,
                Candidates::shares_heap_with,
            )
            .saturating_add(self.by_alias.heap_bytes_delta(
                &prior_aliases,
                String::capacity,
                Candidates::isolated_heap_bytes,
                Candidates::shares_heap_with,
            ))
            .saturating_add(secondary_delta)
    }

    /// Heap that this index adds to the generations already counted.
    pub fn shared_heap_bytes(&self, seen: &mut allocation::Seen) -> usize {
        let secondary = match &self.secondary_prefixes {
            Some(prefixes) if seen.first(prefixes) => self.secondary_isolated_heap_bytes(),
            _ => 0,
        };
        [&self.by_basename, &self.by_alias]
            .into_iter()
            .fold(secondary, |sum, map| {
                sum.saturating_add(map.heap_bytes(seen, String::capacity, Candidates::heap_bytes))
            })
    }

    /// Build a [`CorpusIndex`] in one pass over `(path, aliases)` entries
    /// (typically already sorted by `path`, though unsorted inputs are handled
    /// identically by sorting pairs on `(key, path)`). Produces the exact same
    /// `by_basename` and `by_alias` tables as inserting each document with
    /// [`Self::insert_ordered`], without per-entry persistent B-tree splits.
    pub fn from_sorted_aliases<'a, I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (&'a str, &'a [String])>,
    {
        let iter = entries.into_iter();
        let (lower, _) = iter.size_hint();
        let mut by_basename: Vec<(String, String)> = Vec::with_capacity(lower);
        let mut by_alias: Vec<(String, String)> = Vec::new();
        for (path, aliases) in iter {
            by_basename.push((basename_lc(path), path.to_owned()));
            for alias in aliases {
                by_alias.push((alias.clone(), path.to_owned()));
            }
        }
        Self {
            by_basename: build_name_table(by_basename),
            by_alias: build_name_table(by_alias),
            secondary_prefixes: None,
        }
    }

    /// Index one document under its vault `path`: its file basename and every
    /// frontmatter alias, both lowercased (stage-1 case-insensitivity, §4.5).
    pub fn insert(&mut self, path: &str, doc: &Document) {
        add_to(&mut self.by_basename, basename_lc(path), path, push_unique);
        for alias in doc_aliases(doc) {
            add_to(&mut self.by_alias, alias, path, push_unique);
        }
        if path == DOMAIN_CONFIG_PATH {
            self.set_secondary_prefixes(&secondary_prefixes_from_doc(doc));
        }
    }

    /// Index one document at the position a from-scratch build gives it: a
    /// build inserts in the docs map's (path) order, so every bucket is
    /// path-sorted, and this places `path` at its sorted position. The
    /// incremental corpus pass patches a prior build's index with it
    /// (merkle-spec §6.8), so the patched index equals the from-scratch one.
    pub fn insert_ordered(&mut self, path: &str, doc: &Document) {
        self.insert_ordered_aliases(path, &doc_aliases(doc));
        if path == DOMAIN_CONFIG_PATH {
            self.set_secondary_prefixes(&secondary_prefixes_from_doc(doc));
        }
    }

    /// [`Self::insert_ordered`] from already-extracted aliases
    /// ([`doc_aliases`]), so a parallel residency pass can index a published
    /// slot after dropping its parsed document.
    pub fn insert_ordered_aliases(&mut self, path: &str, aliases: &[String]) {
        add_to(
            &mut self.by_basename,
            basename_lc(path),
            path,
            insert_sorted,
        );
        for alias in aliases {
            add_to(&mut self.by_alias, alias.clone(), path, insert_sorted);
        }
    }

    /// Update a member's aliases in a path-sorted index. Keep its basename
    /// bucket and any unchanged alias buckets shared, even on a collision.
    pub fn replace_aliases(&mut self, path: &str, prior: &[String], current: Vec<String>) {
        use std::collections::BTreeSet;
        let mut added: BTreeSet<_> = current.into_iter().collect();
        for alias in prior.iter().collect::<BTreeSet<_>>() {
            if !added.remove(alias) {
                remove_from(&mut self.by_alias, alias, path);
            }
        }
        for alias in added {
            add_to(&mut self.by_alias, alias, path, insert_sorted);
        }
    }

    /// Drop `path` from the buckets `doc` indexed it under — its basename and
    /// every alias `doc` declares — and drop a bucket it leaves empty, as a
    /// from-scratch build over the remaining documents would never mint it.
    pub fn remove(&mut self, path: &str, doc: &Document) {
        self.remove_aliases(path, &doc_aliases(doc));
        if path == DOMAIN_CONFIG_PATH {
            self.secondary_prefixes = None;
        }
    }

    /// [`remove`](Self::remove) by the aliases `path`'s document was indexed
    /// under ([`doc_aliases`]), for a holder that recorded them instead of
    /// keeping the document (merkle-spec §6.8, a residency slot).
    pub fn remove_aliases(&mut self, path: &str, aliases: &[String]) {
        remove_from(&mut self.by_basename, &basename_lc(path), path);
        for alias in aliases {
            remove_from(&mut self.by_alias, alias, path);
        }
    }

    /// Stage 1 — `getFirstLinkpathDest(linkpath, from)` parity: resolve a
    /// linkpath (a basename, optionally with subdirs and/or a `.md` suffix) to a
    /// vault path, case-insensitively, preferring the source-relative
    /// shortest-unambiguous match, frontmatter aliases included. An unresolved
    /// linkpath returns `None` — unresolved is first-class (§4.5).
    ///
    /// The multi-candidate tie-break is a §13.4 pack-pinned unknown: this is a
    /// deterministic source-relative-then-shortest pick, not an oracle answer.
    #[must_use]
    pub fn resolve_linkpath(&self, linkpath: &str, from: &str) -> Option<String> {
        pick_source_relative(&self.candidates(linkpath), from)
    }

    /// [`CorpusIndex::resolve_linkpath`] together with the set it picked from,
    /// from ONE evaluation of the candidate rule: `(pick, candidates)`, the
    /// candidates sorted by path. The sql projection stores both — `dest_path`
    /// and `link.candidates` — so the two can never disagree.
    #[must_use]
    pub fn resolve_linkpath_with_candidates(
        &self,
        linkpath: &str,
        from: &str,
    ) -> (Option<String>, Vec<String>) {
        let mut candidates = self.linkpath_candidates(linkpath);
        candidates.sort();
        (pick_source_relative(&candidates, from), candidates)
    }

    /// The stage-1 candidate set behind [`CorpusIndex::resolve_linkpath`],
    /// BEFORE the source-relative pick: every vault path the linkpath names
    /// under the same rules (case-insensitive, `.md` optional, a subdir
    /// qualifier matched on whole segments, alias fallback). Empty when the
    /// linkpath dangles or carries a root separator.
    ///
    /// A consumer that must know whether a spelling is UNIQUE — the move plan
    /// minting a new spelling, `move.md` §4 — reads the set; a consumer that
    /// wants the app's answer takes the pick.
    #[must_use]
    pub fn linkpath_candidates(&self, linkpath: &str) -> Vec<String> {
        self.candidates(linkpath).into_owned()
    }

    /// The candidate rule — its one owner. [`CorpusIndex::resolve_linkpath`]
    /// is this set plus the pick and [`CorpusIndex::linkpath_candidates`] is
    /// this set owned, so the pick and the published set cannot disagree. The
    /// set borrows the index bucket whenever a whole bucket is the answer.
    fn candidates(&self, linkpath: &str) -> Cow<'_, [String]> {
        const NONE: &[String] = &[];
        // C-3 (address-grammar § 5.1): a `linkpath` whose head carries a `:`
        // must be root-peeled by the caller first — otherwise the basename
        // fallback turns `sessions:24-01-retro/notes.md` into `notes` and
        // matches the ambient root's `notes.md`. Refusing here makes the
        // fallback intra-root by construction (C-1). Scoped to the head-colon
        // rule only, not the wider `addr::confined`: a `..` spelling is a vault
        // address this seam answers correctly.
        if addr::head_carries_root_separator(linkpath) {
            return Cow::Borrowed(NONE);
        }
        let key = link_key(linkpath);
        let base = key.rsplit('/').next().unwrap_or(key.as_str());
        // A bare linkpath names every file with that basename, else an alias.
        //
        // Subdir linkpath (`a/b`) ⇒ a path ending in `a/b.md` (§4.5), never any
        // `b.md`: the qualifier is part of the address. It matches at the vault
        // root (`a/b.md`) or nested (`c/a/b.md`), on whole segments. A
        // qualifier that matches no candidate leaves the link DANGLING
        // (unresolved is first-class, §4.5) — a missed path never adopts a
        // basename match, which would turn a nonexistent `agents/x/CARD`
        // spelling into an edge onto a real home. The full spelling may still
        // name a frontmatter alias: alias resolution is an exact full-spelling
        // match, not a path walk.
        let bucket = if key.contains('/') {
            if let Some(same_basename) = self.by_basename.get(base) {
                let qualified = format!("{key}.md");
                let narrowed: Vec<String> = same_basename
                    .as_slice()
                    .iter()
                    .filter(|p| matches_qualified_path(p, &qualified))
                    .cloned()
                    .collect();
                if !narrowed.is_empty() {
                    return self.apply_secondary_yield(Cow::Owned(narrowed));
                }
            }
            self.by_alias.get(&key)
        } else {
            self.by_basename
                .get(base)
                .or_else(|| self.by_alias.get(&key))
        };
        let raw = bucket.map_or(Cow::Borrowed(NONE), |paths| Cow::Borrowed(paths.as_slice()));
        self.apply_secondary_yield(raw)
    }

    /// Sole address owner: resolve a ref spelling (`meridian-lock` ref,
    /// wikilink, etc.) to a corpus path. Every plane that turns a spelling into
    /// a document calls this — two owners hash two documents.
    ///
    /// Resolution is a mount lookup: parse address, peel root, then run the
    /// precedence against the corpus that root selects —
    /// 1. spelling is a corpus key (full vault path with `.md`);
    /// 2. spelling + `.md` is a corpus key;
    /// 3. [`CorpusIndex::resolve_linkpath`] (basename/alias).
    ///
    /// `mounts` = names this machine binds; `corpus` = roots loaded. Bound but
    /// unreadable ⇒ grey (§ 8 M6), not parse failure / `file_not_found`.
    #[must_use]
    pub fn resolve_ref(
        &self,
        spelling: &str,
        from: &str,
        corpus: &dyn catalog::NameCorpus,
        mounts: &MountSet,
    ) -> RefResolution {
        let addr = match Addr::parse(spelling) {
            Ok(addr) => addr,
            Err(err) => return RefResolution::Malformed(err),
        };

        let Some(root) = addr.root().cloned() else {
            // Ambient root — majority path.
            return match self.three_rules(spelling, from, |path| corpus.contains(None, path)) {
                Some(path) => RefResolution::Ambient(path),
                None => RefResolution::NotFound {
                    root: None,
                    path: addr.path().to_owned(),
                    selector: addr.has_selector().then(|| addr.selector().to_owned()),
                },
            };
        };

        // S3-R43: unknown name → grey unmounted (declare it); declared-but-
        // unreadable → name the path instead of prescribing a declaration.
        if !mounts.is_bound(&root) {
            return match mounts.unreachable(&root) {
                Some(u) => RefResolution::PathUnseeable {
                    root,
                    path: u.path.clone(),
                    detail: u.detail.clone(),
                },
                None => RefResolution::Unmounted(root),
            };
        }

        // Bound in table but no corpus loaded here — unreachable, never undeclared.
        let Some(index) = corpus.root_index(&root) else {
            return RefResolution::PathUnseeable {
                root,
                path: String::new(),
                detail: "the mount table binds this root, but no corpus for it \
                         was loaded in this process"
                    .to_owned(),
            };
        };

        // Re-confine path to the resolved mount (multi-root has no ambient join).
        if !addr::confined(addr.path()) {
            return RefResolution::Malformed(AddrError::AmbiguousColon {
                found: addr.path().to_owned(),
            });
        }

        // Three rules on the target root only (C-2: no ambient fallback). Miss ⇒
        // file_not_found scoped to that root, not grey. Pass `""` (vault root)
        // instead of ambient `from` — a foreign root shares no sibling directory
        // hierarchy with the calling workspace.
        match index.three_rules(addr.path(), "", |path| corpus.contains(Some(&root), path)) {
            Some(path) => RefResolution::Rooted { root, path },
            None => RefResolution::NotFound {
                root: Some(root),
                path: addr.path().to_owned(),
                selector: addr.has_selector().then(|| addr.selector().to_owned()),
            },
        }
    }

    /// Three rules over one root's corpus (key / key+`.md` / linkpath), shared
    /// by the ambient and mounted arms of [`resolve_ref`].
    fn three_rules(
        &self,
        spelling: &str,
        from: &str,
        contains: impl Fn(&str) -> bool,
    ) -> Option<String> {
        if contains(spelling) {
            return Some(spelling.to_owned());
        }
        let with_md = format!("{spelling}.md");
        if contains(&with_md) {
            return Some(with_md);
        }
        self.resolve_linkpath(spelling, from)
    }
}

/// One mounted root's corpus, as the resolver sees it: its documents and its
/// own name index. Every mounted root is the same shape — the kind taxonomy
/// left the schema, and a mounted tree's documents are parsed
/// wherever they came from.
#[derive(Debug)]
pub struct MountedRoot<'a> {
    index: CorpusIndex,
    docs: &'a Docs,
}

impl MountedRoot<'_> {
    /// This root's documents.
    #[must_use]
    pub fn docs(&self) -> &Docs {
        self.docs
    }
}

/// The root-keyed corpus (`docs/address-grammar.md` § 7.2): the ambient root's
/// documents, plus one entry per mounted root, keyed by canonical mount name.
///
/// `config`/`fs` load each root's documents into it before resolution runs, so
/// the resolver needs no paths and `model` needs no filesystem. Borrowed, never
/// owning — a corpus is large and already lives in the caller's hands.
#[derive(Debug)]
pub struct RootedCorpus<'a> {
    ambient: &'a Docs,
    mounted: BTreeMap<MountName, MountedRoot<'a>>,
    /// The filter that decided which ambient paths are in this map, when the
    /// builder supplied it. `None` = this corpus cannot say, never "everything
    /// is in the domain" — see [`RootedCorpus::in_hash_domain`].
    ambient_domain: Option<&'a dyn HashDomain>,
    /// The disk behind the ambient root, when the builder supplied it. `None` =
    /// this corpus cannot say whether a path it does not hold is absent or
    /// merely unhashed — see [`RootedCorpus::on_ambient_disk`].
    ambient_disk: Option<&'a dyn AmbientDisk>,
}

/// The §12 hash-domain question, asked by whoever holds a corpus and answered
/// by whoever built it (`fs::Domain`).
///
/// `model` owns no filesystem, so it owns the QUESTION and never the filter.
/// The question is load-bearing on the colour plane: a corpus is the hash
/// domain, so a target absent from it is *outside sight* rather than *missing*
/// whenever the domain excludes it, and only the domain can tell the two apart
/// (`wire-contract.md` §12.1, verdict-plane clause).
pub trait HashDomain: std::fmt::Debug {
    /// Do this root-relative path's bytes enter the merkle root?
    ///
    /// `false` means "not hashed", never "not addressable": the excluded file
    /// is still served by every door the caller names a path at.
    fn contains(&self, rel: &str) -> bool;

    /// Declared secondary-place prefixes whose candidates yield to any
    /// candidate outside them during stage-1 link/ref resolution.
    fn secondary_prefixes(&self) -> &[String] {
        &[]
    }
}

/// The existence question — "is there a file at this ambient-root-relative
/// path?" — asked by whoever holds a corpus and answered by whoever built it
/// (`fs::AmbientRootDisk`).
///
/// Same division as [`HashDomain`]: `model` owns no filesystem, so it owns the
/// QUESTION. The question is load-bearing on the colour plane because
/// **absence outranks domain membership** (`wire-contract.md` §12.1,
/// verdict-plane clause; session decision 0049): the corpus map cannot tell an
/// out-of-domain file that is PRESENT from one that is DELETED — both are
/// missing from it for the same reason — and only a disk read separates them. A
/// grey "not in the hash domain" over a file that is not there is a false
/// sentence, and it fails in the certifying direction.
pub trait AmbientDisk: std::fmt::Debug {
    /// Does a file exist at this ambient-root-relative path?
    ///
    /// The path is resolved against the ambient root the corpus was built from,
    /// never against the caller's working directory (session decision 0045: a
    /// named target is assessed by READING it, at the root it resolves under).
    ///
    /// `None` = **this path is not askable here** — it does not spell a location
    /// strictly inside the root, so no read happened. The implementor never
    /// answers `false` for a path it did not read: `false` is a MEASURED
    /// absence and the colour plane turns it into a red.
    fn exists(&self, rel: &str) -> Option<bool>;
}

impl<'a> RootedCorpus<'a> {
    /// The single-root world: an ambient corpus and no mounts.
    #[must_use]
    pub fn ambient(docs: &'a Docs) -> Self {
        RootedCorpus {
            ambient: docs,
            mounted: BTreeMap::new(),
            ambient_domain: None,
            ambient_disk: None,
        }
    }

    /// Record the hash domain the ambient map was built under. Chainable.
    ///
    /// A face that colours pins supplies this; without it the corpus answers
    /// [`in_hash_domain`](Self::in_hash_domain) with `None` and the colour
    /// plane keeps its pre-0034 behaviour rather than guessing.
    #[must_use]
    pub fn with_hash_domain(mut self, domain: &'a dyn HashDomain) -> Self {
        self.ambient_domain = Some(domain);
        self
    }

    /// Record the disk the ambient map was built from. Chainable.
    ///
    /// A face that colours pins supplies this beside
    /// [`with_hash_domain`](Self::with_hash_domain); without it the corpus
    /// answers [`on_ambient_disk`](Self::on_ambient_disk) with `None` and the
    /// colour plane cannot separate an out-of-domain PRESENT target from a
    /// DELETED one, so it says the weaker of the two things rather than guessing.
    #[must_use]
    pub fn with_ambient_disk(mut self, disk: &'a dyn AmbientDisk) -> Self {
        self.ambient_disk = Some(disk);
        self
    }

    /// The ambient hash domain this corpus was built under, when the builder
    /// supplied one — for a face that must carry it further, never to re-answer
    /// [`in_hash_domain`](Self::in_hash_domain) by hand.
    #[must_use]
    pub fn hash_domain(&self) -> Option<&'a dyn HashDomain> {
        self.ambient_domain
    }

    /// Is `path` inside the hash domain of the root it belongs to?
    ///
    /// `None` = **cannot say** — no domain was supplied for that root. Callers
    /// must not read `None` as `true`: the whole point of the question is that
    /// absence from the corpus map means two different things.
    ///
    /// Mounted roots answer `None` today: each is built by its own workspace's
    /// domain and no face carries those filters here yet.
    #[must_use]
    pub fn in_hash_domain(&self, root: Option<&MountName>, path: &str) -> Option<bool> {
        match root {
            None => self.ambient_domain.map(|d| d.contains(path)),
            Some(_) => None,
        }
    }

    /// Is there a file at `path` on the ambient root's disk?
    ///
    /// `None` = **cannot say** — no disk was supplied, exactly as
    /// [`in_hash_domain`](Self::in_hash_domain) answers when no domain was.
    /// Callers must not read `None` as `true`.
    ///
    /// Mounted roots answer `None`: a miss inside a mounted root is already
    /// measured by resolution (`RefResolution::NotFound { root: Some(_), .. }`),
    /// so nothing here needs to re-ask it. The ambient root is the one whose
    /// absence the corpus map cannot express, because the hash domain removes
    /// present files from that map for a reason that has nothing to do with the
    /// disk.
    #[must_use]
    pub fn on_ambient_disk(&self, root: Option<&MountName>, path: &str) -> Option<bool> {
        match root {
            None => self.ambient_disk.and_then(|d| d.exists(path)),
            Some(_) => None,
        }
    }

    /// Bind one mounted root's corpus under its canonical name, building that
    /// root's own name index (honoring any in-domain `meridian/domain.md`
    /// `secondary:` declaration). Chainable.
    #[must_use]
    pub fn with_root(mut self, name: MountName, docs: &'a Docs) -> Self {
        let mut index = CorpusIndex::new();
        for (path, doc) in docs {
            index.insert(path, doc);
        }
        self.mounted.insert(name, MountedRoot { index, docs });
        self
    }

    /// [`Self::with_root`] with explicit normalized `secondary:` prefixes from
    /// that mounted root's loaded domain config (required when its
    /// `meridian/domain.md` is self-ignored or `mdfs_config.yaml` is in use).
    #[must_use]
    pub fn with_root_secondary(
        mut self,
        name: MountName,
        docs: &'a Docs,
        secondary_prefixes: &[String],
    ) -> Self {
        let mut index = CorpusIndex::new();
        for (path, doc) in docs {
            index.insert(path, doc);
        }
        index.set_secondary_prefixes(secondary_prefixes);
        self.mounted.insert(name, MountedRoot { index, docs });
        self
    }

    /// The ambient root's documents.
    #[must_use]
    pub fn ambient_docs(&self) -> &Docs {
        self.ambient
    }

    /// One mounted root, by canonical name.
    #[must_use]
    pub fn root(&self, name: &MountName) -> Option<&MountedRoot<'a>> {
        self.mounted.get(name)
    }

    /// Every root whose corpus is loaded here.
    pub fn loaded_names(&self) -> impl Iterator<Item = &MountName> {
        self.mounted.keys()
    }
}

/// Root-aware resolution outcome.
///
/// Keep [`Unmounted`] distinct from [`NotFound`]: unmounted = outside sight
/// (grey); missing file in a mounted root = measured absence (`file_not_found`).
///
/// [`Unmounted`]: RefResolution::Unmounted
/// [`NotFound`]: RefResolution::NotFound
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefResolution {
    /// Ambient root → corpus path.
    Ambient(String),
    /// Mounted root → path inside that root (never ambient same-basename).
    Rooted {
        /// Canonical root the address named.
        root: MountName,
        /// Corpus path inside that root.
        path: String,
    },
    /// Root undeclared. **Grey**, never red / `file_not_found`.
    Unmounted(MountName),
    /// Root declared but unreadable (S3-R43). Grey; refusal names the path.
    PathUnseeable {
        root: MountName,
        /// Bound path; empty only when the caller loaded no corpus for a bound root.
        path: String,
        detail: String,
    },
    /// Well-formed, root bound+readable, path missing in that root's corpus.
    /// Carries root/path/selector so the refusal can scope `file_not_found` to
    /// the miss (address-grammar § 5.2 F4). Parts come from the parsed address;
    /// callers must not re-split joined spellings (decision 14).
    NotFound {
        /// Root of the miss — `None` = ambient.
        root: Option<MountName>,
        path: String,
        /// Selector as carried (`None` = page grain).
        selector: Option<String>,
    },
    /// Malformed address, or opaque root with a selector.
    Malformed(AddrError),
}

impl RefResolution {
    /// Corpus path if resolved. Drops root — callers that need root read the variant.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            RefResolution::Ambient(path) | RefResolution::Rooted { path, .. } => Some(path),
            _ => None,
        }
    }

    /// Undeclared root, if any. Not true for [`PathUnseeable`] (declared; S3-R43).
    #[must_use]
    pub fn unmounted(&self) -> Option<&MountName> {
        match self {
            RefResolution::Unmounted(root) => Some(root),
            _ => None,
        }
    }

    /// Did this address name a root that is declared but unreadable here?
    #[must_use]
    pub fn path_unseeable(&self) -> Option<(&MountName, &str, &str)> {
        match self {
            RefResolution::PathUnseeable { root, path, detail } => {
                Some((root, path.as_str(), detail.as_str()))
            }
            _ => None,
        }
    }
}

/// Whether vault path `path` is the file a subdir-qualified linkpath names:
/// it equals `qualified_lc`, or ends with it at a segment boundary
/// (`…/{qualified_lc}`), compared case-insensitively. `qualified_lc` is the
/// caller's key and is already lowercase. An ASCII path compares in place; any
/// other path is lowercased first.
#[must_use]
pub fn matches_qualified_path(path: &str, qualified_lc: &str) -> bool {
    fn ends_at_segment(path: &[u8], tail: &[u8], eq: impl Fn(&[u8], &[u8]) -> bool) -> bool {
        match path.len().checked_sub(tail.len()) {
            None => false,
            Some(0) => eq(path, tail),
            Some(cut) => path[cut - 1] == b'/' && eq(&path[cut..], tail),
        }
    }
    let tail = qualified_lc.as_bytes();
    if path.is_ascii() {
        ends_at_segment(path.as_bytes(), tail, <[u8]>::eq_ignore_ascii_case)
    } else {
        ends_at_segment(path.to_lowercase().as_bytes(), tail, |a, b| a == b)
    }
}

/// Normalize a linkpath to its stage-1 lookup key: trimmed, trailing `.md`
/// stripped, lowercased. Shared by [`CorpusIndex::candidates`] and
/// [`catalog::ambient_link_bloom`] so bloom filtering cannot diverge from
/// link resolution.
#[must_use]
pub fn link_key(linkpath: &str) -> String {
    linkpath.trim().trim_end_matches(".md").to_lowercase()
}

/// Lowercased file basename without its `.md` suffix — the stage-1 index key.
#[must_use]
pub fn basename_lc(path: &str) -> String {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".md")
        .to_lowercase()
}

/// Push `value` only if absent (the index is a set per key).
fn push_unique(bucket: &mut Vec<String>, value: &str) {
    if !bucket.iter().any(|v| v == value) {
        bucket.push(value.to_string());
    }
}

/// Insert `value` at its sorted position, only if absent.
fn insert_sorted(bucket: &mut Vec<String>, value: &str) {
    if let Err(at) = bucket.binary_search_by(|v| v.as_str().cmp(value)) {
        bucket.insert(at, value.to_string());
    }
}

fn add_to(map: &mut NameTable, key: String, path: &str, add: fn(&mut Vec<String>, &str)) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, Candidates::One(path.to_owned()));
        }
        Some(Candidates::Many(paths)) => add(Arc::make_mut(paths), path),
        Some(bucket) => {
            if bucket.as_slice()[0] != path {
                let mut paths = bucket.as_slice().to_vec();
                add(&mut paths, path);
                *bucket = Candidates::Many(Arc::new(paths));
            }
        }
    }
}

/// Build a [`NameTable`] from `(key, path)` pairs in one bottom-up sorted pass,
/// deduplicating equal `(key, path)` entries and keeping every bucket sorted by
/// path — exact parity with [`add_to`] + [`insert_sorted`].
fn build_name_table(mut pairs: Vec<(String, String)>) -> NameTable {
    if pairs.is_empty() {
        return NameTable::new();
    }
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    pairs.dedup();
    let mut iter = pairs.into_iter().peekable();
    std::iter::from_fn(|| {
        let (key, first_path) = iter.next()?;
        if iter.peek().is_some_and(|(next_key, _)| *next_key == key) {
            let mut paths = vec![first_path];
            while let Some((_, path)) = iter.next_if(|(next_key, _)| *next_key == key) {
                paths.push(path);
            }
            Some((key, Candidates::Many(Arc::new(paths))))
        } else {
            Some((key, Candidates::One(first_path)))
        }
    })
    .collect()
}

/// Remove `value` from `key`'s bucket; an emptied bucket leaves the map.
fn remove_from(map: &mut NameTable, key: &str, value: &str) {
    let Some(bucket) = map.get_mut(key) else {
        return;
    };
    match bucket {
        Candidates::One(path) => {
            if path == value {
                map.remove(key);
            }
        }
        Candidates::Many(paths) => {
            let paths = Arc::make_mut(paths);
            paths.retain(|path| path != value);
            if paths.len() == 1 {
                *bucket = Candidates::One(paths.remove(0));
            }
        }
    }
}

/// Frontmatter aliases (lowercased) for stage-1 alias resolution. The flat
/// frontmatter parse keeps the `aliases` value as one string, so the inline list
/// `[a, b]` (or a bare single value) is parsed here.
///
/// Public because the sql cache's append delta (`view::store`) must speak the
/// SAME alias keys the resolver indexes — a second parser would drift.
#[must_use]
pub fn doc_aliases(doc: &Document) -> Vec<String> {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return Vec::new();
    };
    let NodeKind::Frontmatter { map } = &fm.kind else {
        return Vec::new();
    };
    map.0
        .iter()
        .find(|(k, _)| k == "aliases" || k == "alias")
        .map(|(_, v)| parse_alias_list(v))
        .unwrap_or_default()
}

/// Parse an inline frontmatter alias value: `[a, b]`, `a, b`, or a bare `a`.
///
/// Public for the same consumer as [`doc_aliases`]: the sql cache's append
/// delta parses OLD alias values back out of its own frontmatter rows.
#[must_use]
pub fn parse_alias_list(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|s| s.trim().trim_matches(['"', '\'']).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The tags one frontmatter `tag`/`tags` key declares, in document order.
///
/// Takes the frontmatter BLOCK — fence-to-fence or its interior, both accepted
/// — rather than a parsed value, because [`YamlMap`] keeps only the key LINE's
/// remainder and a YAML **block sequence** puts every item on a following line.
/// Reading tags off the map alone is what made the sql projection blind to
///
/// ```yaml
/// tags:
///   - type/decision
///   - topic/doc-system
/// ```
///
/// while `policy`'s independent `yaml_serde` parse saw it — 98 pages in the
/// fleet corpus projected zero tag rows, and a block-form rule page registered
/// and armed under `mrd rules` while `mrd sql` reported it did not exist (card
/// `tag-all-block-form-blindness`).
///
/// Public, and the ONE tag parser, for the reason [`parse_alias_list`] is
/// public: `view`'s projection and `policy`'s rule registration both answer
/// *what tags does this page claim*, and a second parser drifts. These two
/// already had.
///
/// Three legal spellings, all served: flow sequence (`[a, b]`, including the
/// multi-line form), bare scalar (`a`), and block sequence. Comment lines
/// inside a block sequence are skipped; any other non-item line ends it, so an
/// unrecognized shape yields the tags read so far rather than a guess.
#[must_use]
pub fn fm_tags(block: &str, key: &str) -> Vec<String> {
    let lines: Vec<&str> = block.lines().collect();
    let Some((at, remainder)) = fm_key_line(&lines, key) else {
        return Vec::new();
    };
    let remainder = fm_uncomment(remainder);

    // A quoted scalar that is not a flow list is ONE tag, comma or no comma:
    // `tags: "a, b"` is a single YAML string, and splitting it would invent a
    // second tag — and could register a rule page the YAML reading never
    // offered. `scalar::Scalar`'s own law says the same ("Quoted is a STRING in
    // every schema").
    //
    // A whole-value-quoted FLOW LIST is the exception, and a ruled one: § A.6's
    // value plane decodes the transport quoting first, and the decoded text is
    // then read as the list it spells (`view/tests/a6_value_decode.rs ::
    // quoted_flow_list_yields_clean_tag_rows` — `tags: "[a, b]"` is two clean
    // items, never one mangled string). Decode, THEN decide.
    if let scalar::Scalar::Quoted(one) = scalar::decode(remainder)
        && !is_flow_list(&one)
    {
        return tag_item(&one).into_iter().collect();
    }

    let value = fm_flow_join(&lines, at, scalar::text(remainder));
    if !value.trim().is_empty() {
        return parse_tag_list(&value);
    }

    // The key line carries no value: a flow list on the line below, a block
    // sequence, or nothing at all.
    if let Some(flow) = fm_flow_below(&lines, at) {
        return parse_tag_list(&flow);
    }
    fm_block_items(&lines, at)
        .iter()
        .filter_map(|item| tag_item(item))
        .collect()
}

/// A YAML **block scalar** header as a key line's remainder spells it: `>` or
/// `|`, an optional chomping indicator (`-` strip / `+` keep, default clip),
/// an optional explicit indentation digit, and nothing else but spaces or a
/// comment. Anything else is not a header — `> foo` is not a block scalar, and
/// this returns `None` rather than guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockHeader {
    /// `|` keeps every line break; `>` folds them (YAML 1.2 § 8.1.3).
    literal: bool,
    chomp: Chomp,
    /// The explicit indentation indicator, when the author wrote one.
    indent: Option<usize>,
}

/// What happens to the trailing line breaks of a block scalar. **Clip is the
/// default, and clip keeps ONE `\n`** — which is why every block scalar's value
/// is multi-line, folded ones included (measured against `PyYAML`, card
/// `mrd-frontmatter-block-scalar-decoder-gap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chomp {
    Clip,
    Strip,
    Keep,
}

/// Parse a key line's remainder as a block-scalar header. `None` = not one.
fn block_header(remainder: &str) -> Option<BlockHeader> {
    let s = remainder.trim();
    let mut chars = s.chars();
    let literal = match chars.next()? {
        '|' => true,
        '>' => false,
        _ => return None,
    };
    let mut header = BlockHeader {
        literal,
        chomp: Chomp::Clip,
        indent: None,
    };
    let rest: String = chars.collect();
    // The indicators bind to the header; whatever follows the first space must
    // be a comment or nothing. `> foo` is NOT a block scalar (it is not even
    // valid YAML), and reading it as one would swallow the next lines.
    let (indicators, tail) = match rest.find([' ', '\t']) {
        Some(i) => (&rest[..i], rest[i..].trim_start()),
        None => (rest.as_str(), ""),
    };
    if !tail.is_empty() && !tail.starts_with('#') {
        return None;
    }
    for ch in indicators.chars() {
        match ch {
            '-' => header.chomp = Chomp::Strip,
            '+' => header.chomp = Chomp::Keep,
            '1'..='9' => header.indent = Some(ch as usize - '0' as usize),
            '#' => break,
            // A payload after the indicator is not a block scalar at all.
            _ => return None,
        }
    }
    Some(header)
}

/// **The frontmatter block-scalar reader** — the ONE decoder both published
/// faces call, so `read`'s `props[]` and `sql`'s `frontmatter` cannot answer
/// differently.
///
/// Before this, both faces served a block scalar as its INDICATOR BYTE: a page
/// carrying `description: >` and six indented lines published `">"` on `read`
/// and `">"` in `sql`, while `PyYAML` read the whole 459-character text.
///
/// Measured across the live corpora that surfaced it, dozens of pages carried
/// such a scalar. The pages are valid YAML — this was a decoder gap, never
/// corpus damage.
///
/// Serde-free by the crate law (`testsuite/tests/yaml_confinement.rs`): the
/// folding is written here against YAML 1.2 § 8.1.2-8.1.3 and pinned against
/// `PyYAML` by a matrix test, which is the only honest way to hold a hand-rolled
/// parser to a standard.
///
/// - **Content**: the following lines indented at or beyond the block indent —
///   the explicit indicator when the author wrote one, else the indentation of
///   the first non-empty line. A blank line belongs to the block whatever its
///   own indentation; the first non-empty line indented LESS ends it (the next
///   key, or the closing fence).
/// - **Literal** (`|`): line breaks kept.
/// - **Folded** (`>`): a break between two ordinary lines becomes a space; a
///   run of *k* blank lines becomes *k* newlines; a break adjacent to a
///   MORE-indented line is kept (that is what makes indented examples survive
///   folding).
/// - **Chomping**: clip (default) leaves exactly one trailing `\n` when there
///   is content, strip leaves none, keep leaves every trailing break.
fn fm_block_scalar(lines: &[&str], at: usize, header: BlockHeader) -> String {
    let body = &lines[at + 1..];
    let indent = header.indent.or_else(|| {
        body.iter()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
    });
    // A header with no content at all publishes the empty string, never the
    // indicator byte — EXCEPT under `keep`, which keeps the empty lines
    // themselves (`|+` over two blanks is "\n\n"). This arm runs before the
    // block indent is even known, because with no non-empty line there is
    // nothing to measure it from; the earlier version returned here
    // unconditionally and swallowed chomping (B2, review seat `79c5905c`).
    let Some(indent) = indent.filter(|i| *i > 0) else {
        let blanks = body.iter().take_while(|l| l.trim().is_empty()).count();
        return match header.chomp {
            Chomp::Keep => "\n".repeat(blanks),
            Chomp::Clip | Chomp::Strip => String::new(),
        };
    };

    // (text, more_indented) per content line; blanks are None.
    //
    // A whitespace-only line is EMPTY only while it stays inside the block
    // indent. Indented past it, those extra spaces are content (§ 8.1.1.1) and
    // the line is more-indented, so a folded scalar keeps the breaks around it
    // instead of folding them to a space — PyYAML reads `a`/`   `/`b` at
    // indent 2 as "a\n \nb\n" under BOTH indicators.
    let mut content: Vec<Option<(String, bool)>> = Vec::new();
    for line in body {
        let blank = line.trim().is_empty();
        if blank && line.len() <= indent {
            content.push(None);
            continue;
        }
        let width = line.len() - line.trim_start().len();
        if !blank && width < indent {
            break;
        }
        let text = line[indent..].to_string();
        content.push(Some((text, width > indent)));
    }
    // Trailing blanks are chomping's business, not content's.
    let last_text = content.iter().rposition(Option::is_some);
    let Some(last_text) = last_text else {
        // No content at all: `keep` still keeps the empty lines (`|+` over two
        // blanks is "\n\n"), clip and strip have nothing to keep.
        return match header.chomp {
            Chomp::Keep => "\n".repeat(content.len()),
            Chomp::Clip | Chomp::Strip => String::new(),
        };
    };
    let trailing_blanks = content.len() - last_text - 1;
    content.truncate(last_text + 1);

    let mut out = String::new();
    let mut blanks = 0usize;
    let mut prev_more_indented = false;
    let mut seen_content = false;
    for entry in &content {
        match entry {
            None => blanks += 1,
            Some((text, more_indented)) => {
                if seen_content {
                    let breaks = if header.literal {
                        // Every break is a break, blank lines included: the
                        // line's own, plus one per blank.
                        blanks + 1
                    } else if *more_indented || prev_more_indented {
                        // § 8.1.3 `b-l-spaced(n) ::= b-as-line-feed l-empty(n)*`
                        // — a break beside a more-indented line is a LINE FEED
                        // and each following empty line adds another. The two
                        // arms are ADDITIVE; testing `blanks > 0` first made
                        // them exclusive and lost a newline after every
                        // more-indented line followed by a blank.
                        blanks + 1
                    } else {
                        // k blank lines = k+1 breaks = k newlines; none folds
                        // to a space.
                        blanks
                    };
                    if breaks == 0 {
                        out.push(' ');
                    } else {
                        for _ in 0..breaks {
                            out.push('\n');
                        }
                    }
                } else {
                    // LEADING blanks precede the first content line, so they
                    // carry no line of their own: k blanks are k newlines under
                    // both indicators. Counting the first content line as
                    // "preceded by a line" emitted k+1 and put a phantom break
                    // at the head of every literal scalar that opens blank.
                    for _ in 0..blanks {
                        out.push('\n');
                    }
                }
                out.push_str(text);
                blanks = 0;
                prev_more_indented = *more_indented;
                seen_content = true;
            }
        }
    }

    match header.chomp {
        Chomp::Strip => {}
        Chomp::Clip => out.push('\n'),
        Chomp::Keep => {
            out.push('\n');
            for _ in 0..trailing_blanks {
                out.push('\n');
            }
        }
    }
    out
}

/// **Does this key's line carry a block-scalar header?** — the question a
/// value-publishing seam must ask before it decodes.
///
/// The flat map ([`YamlMap`]) stores a block scalar's ALREADY-DECODED text.
/// Running that text through the § A.6.1 quoting decode a second time is not a
/// no-op: [`scalar::decode`] opens with `value.trim()`, which is right for a
/// key line's colon remainder and **wrong** for decoded block-scalar text — it
/// eats the trailing newline clip chomping just produced, the leading newline
/// a leading blank line produced, and the leading spaces an explicit
/// indentation indicator preserved.
///
/// PR 189 review (seat `79c5905c`) measured exactly that: `sql` served the
/// card page's 459 characters and `read`'s `props[]` served 458, the newline
/// gone rather than escaped — the two faces the card exists to reconcile,
/// still disagreeing one layer above the decoder.
#[must_use]
pub fn fm_is_block_scalar(block: &str, key: &str) -> bool {
    let lines: Vec<&str> = block.lines().collect();
    fm_key_line(&lines, key).is_some_and(|(_, remainder)| block_header(remainder).is_some())
}

/// The value a published seam serves for `key`, given the map's `stored` text:
/// the § A.6.1 decode for every ordinary shape, and block-scalar text
/// VERBATIM — it was decoded when the map was built.
///
/// The branch lives here, once, rather than at each seam: `scalar::text` is the
/// door for `read`'s `props[]`, the script face's `fm`, and the run plane's
/// bindings (`scalar.rs`), and a rule spelled three times is three chances to
/// spell it differently.
#[must_use]
pub fn fm_publish(block: &str, key: &str, stored: &str) -> String {
    if fm_is_block_scalar(block, key) {
        return stored.to_owned();
    }
    scalar::text(stored)
}

/// [`fm_publish`] for a seam that holds a whole [`Document`]: the published
/// text of one frontmatter key, or `None` when the page has no frontmatter or
/// does not declare the key.
///
/// The block bytes are the point. `fm_publish` cannot be asked from a
/// [`YamlMap`] alone, because *"is this a block scalar"* is a fact about the
/// key LINE and the map has already thrown the line away. Every seam that
/// wants the answer therefore needs the same three moves — find the
/// frontmatter node, slice its span out of `doc.raw`, look the key up — and
/// this is that walk, once.
///
/// It exists because it was already written four times. `preset`, `realise`
/// and `mrd`'s `realise_cmd` each carried a byte-identical private `find`
/// closure over the frontmatter node followed by [`scalar::text`], and
/// `wire-serve`'s `read_props` carried a fourth near-copy — the shape PR 189's
/// review named as *"a rule spelled three times is three chances to spell it
/// differently"*, which is exactly how those three came to be spelled without
/// the block-scalar branch at all (card
/// `scalar-text-trims-config-key-block-scalars`).
///
/// **Three of those four now share this walk; `read_props` keeps its own
/// deliberately** — it slices the block ONCE and loops every key, where a
/// per-key doc walk would re-walk the document N times. So grepping for
/// `fm_doc_publish` does NOT enumerate every seam that publishes a frontmatter
/// value: it finds three, and the largest published face is the fourth.
///
/// Not every `scalar::text` caller wants this. `run`'s binding parser
/// (`run/src/address.rs`) reads a value whose grammar is `[[#^id]]`, and the
/// trim it gets from `scalar::text` is load-bearing there: a `>`-folded
/// binding publishes a trailing newline that would push the closing `]]` out
/// of reach of the parser's suffix strip. A seam earns this function by
/// publishing a value to a caller, not by reading frontmatter.
#[must_use]
pub fn fm_doc_publish(doc: &Document, key: &str) -> Option<String> {
    let fm = find_frontmatter(&doc.root)?;
    let NodeKind::Frontmatter { map } = &fm.kind else {
        return None;
    };
    let block = doc.raw.get(fm.span.clone()).unwrap_or_default();
    map.0
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, stored)| fm_publish(block, key, stored))
}

/// The value one frontmatter key PUBLISHES, read off the BLOCK — § A.6.1′.
///
/// A key line that carries a scalar serves it decoded (§ A.6.1, through
/// [`scalar::decode`]). A key line that carries nothing, followed by a YAML
/// **block sequence**, serves that sequence rendered as the flow-style text it
/// spells: `[a, b]`, items verbatim, spelling kept — `- "[[x]]"` renders
/// `["[[x]]"]`, exactly what the same list on the key line is served as. A
/// multi-line flow sequence joins ([`fm_flow_join`]). `None` when the key is
/// absent; `Some("")` when the key line is bare and no sequence follows — the
/// engine never invents `[]`.
///
/// Why this exists: [`YamlMap`] keeps only the key LINE's remainder, so every
/// block-sequence value read off the map alone is the empty string. On the
/// fleet corpus 50 of 50 `agents:` rows projected `''` while every one named
/// its ids on the following lines, and a sql absence claim over a list-valued
/// key read clean while proving nothing (card `fm-block-list-sql-empty`).
/// [`fm_tags`] had closed that for `tag`/`tags` only; this is the same walk
/// for EVERY key, and the two share it ([`fm_block_items`], [`fm_flow_join`])
/// so there is one block-sequence reader, never a third.
///
/// The rendering is TEXT, never a YAML node: a consumer that wants the items
/// splits it the way [`parse_alias_list`] / [`parse_tag_list`] already split a
/// flow list.
#[must_use]
pub fn fm_value(block: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = block.lines().collect();
    let (at, remainder) = fm_key_line(&lines, key)?;
    let remainder = fm_uncomment(remainder);
    // A block scalar's value is on the FOLLOWING lines; the key line carries
    // only its header. Before this arm, `>` was non-empty, so the walk below
    // returned the indicator byte and never looked further (card
    // `mrd-frontmatter-block-scalar-decoder-gap`).
    if let Some(header) = block_header(remainder) {
        return Some(fm_block_scalar(&lines, at, header));
    }
    let value = match scalar::decode(remainder) {
        scalar::Scalar::Quoted(one) => return Some(one),
        scalar::Scalar::Plain(plain) => fm_flow_join(&lines, at, plain.to_string()),
    };
    if !value.is_empty() {
        return Some(value);
    }
    if let Some(flow) = fm_flow_below(&lines, at) {
        return Some(flow);
    }
    let items = fm_block_items(&lines, at);
    if items.is_empty() {
        return Some(String::new());
    }
    Some(format!("[{}]", items.join(", ")))
}

/// A key line's remainder with a comment-only remainder (`key: # note`) read
/// as no value: in YAML the comment is not the value, which is the block that
/// follows, or nothing.
fn fm_uncomment(remainder: &str) -> &str {
    if remainder.trim_start().starts_with('#') {
        ""
    } else {
        remainder
    }
}

/// Join a flow sequence that spans lines (`key: [a,` / `  b]`): strip
/// unquoted YAML `#` comments per line before joining (preserving Obsidian
/// flow `#tag` items like `[#a, #b]`, plain scalar apostrophes like `[Bob's Note]`,
/// and `\"`/`''` escapes) and accept either an indented or column-0 closing `]`.
/// Continuation is indented by construction (except a column-0 closing `]`);
/// any other column-0 line is the next key or closing fence, and an unclosed
/// sequence serves what it opened rather than swallowing the rest of the
/// frontmatter. A value that is not a flow sequence passes through.
fn fm_flow_join(lines: &[&str], at: usize, value: String) -> String {
    if !value.starts_with('[') {
        return value;
    }
    let mut value = strip_yaml_comment(&value, YamlScanMode::Flow)
        .trim()
        .to_string();
    if !has_unquoted_byte(&value, b']') {
        for line in &lines[at + 1..] {
            let uncommented = strip_yaml_comment(line, YamlScanMode::Flow).trim();
            if uncommented.is_empty() {
                continue;
            }
            if !line.starts_with([' ', '\t']) && !uncommented.starts_with(']') {
                break;
            }
            value.push(' ');
            value.push_str(uncommented);
            if has_unquoted_byte(uncommented, b']') {
                break;
            }
        }
    }
    value
}

/// The items of the YAML block sequence that follows the key line at `at`,
/// each the text after its `-` marker, trimmed, spelling kept (quotes and all
/// — the item lanes decide what to strip), with any trailing unquoted YAML `#`
/// comment (preceded by whitespace) removed so rendered flow text stays valid.
/// Items may be indented or sit at column 0 ([`fm_is_col0_item`]). Blank and
/// comment lines do not end a sequence; any other column-0 line (the next key,
/// or the closing fence) does, and so does an indented shape that is not an
/// item — stop, never guess.
fn fm_block_items(lines: &[&str], at: usize) -> Vec<String> {
    let mut items = Vec::new();
    let mut next = at + 1;
    while let Some(line) = lines.get(next) {
        next += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with([' ', '\t']) && !fm_is_col0_item(line) {
            break;
        }
        let Some(item) = fm_item_text(trimmed) else {
            break;
        };
        if !item.is_empty() {
            let cleaned = strip_yaml_comment(item, YamlScanMode::BlockItem).trim();
            if !cleaned.is_empty() {
                items.push(cleaned.to_string());
            }
            continue;
        }
        // A bare `-` carries its value on the lines indented past the dash,
        // folded with spaces; with none below it the entry is null, which
        // renders nothing.
        let dash_indent = line.len() - line.trim_start().len();
        let mut parts: Vec<&str> = Vec::new();
        while let Some(below) = lines.get(next) {
            let text = below.trim();
            let indent = below.len() - below.trim_start().len();
            if text.is_empty() || text.starts_with('#') || indent <= dash_indent {
                break;
            }
            let cleaned = strip_yaml_comment(text, YamlScanMode::BlockItem).trim();
            if !cleaned.is_empty() {
                parts.push(cleaned);
            }
            next += 1;
        }
        if !parts.is_empty() {
            items.push(parts.join(" "));
        }
    }
    items
}

/// A flow sequence that opens on the first content line below a value-less
/// key (`tags:` then `  [a, b]`), joined like one on the key line; `None` when
/// that line is not an indented `[`.
fn fm_flow_below(lines: &[&str], at: usize) -> Option<String> {
    let (index, line) = lines
        .iter()
        .enumerate()
        .skip(at + 1)
        .find(|(_, l)| !l.trim().is_empty() && !l.trim().starts_with('#'))?;
    if !line.starts_with([' ', '\t']) || !line.trim().starts_with('[') {
        return None;
    }
    Some(fm_flow_join(lines, index, line.trim().to_string()))
}

/// Parse a frontmatter tag value written on the key line: `[a, b]`, `a, b`, or
/// a bare `a`. The item lane of [`fm_tags`], public for a caller that already
/// holds the value (the sql cache's append delta reads OLD values back out of
/// its own frontmatter rows, the way [`parse_alias_list`] serves aliases).
///
/// Case is PRESERVED — unlike aliases, a tag is not a resolution key.
#[must_use]
pub fn parse_tag_list(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| trimmed.trim_start_matches('[').trim_end_matches(']'));
    inner.split(',').filter_map(tag_item).collect()
}

/// One tag as written → the stored spelling: trimmed, unquoted, `#` dropped.
/// Empty is no tag.
fn tag_item(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches(['"', '\'']);
    let s = s.strip_prefix('#').unwrap_or(s).trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Split a `caps:` VALUE into cap tokens — the ONE tokenizer for the
/// capability grammar, called by BOTH capability planes.
///
/// It takes the value as [`fm_value`] serves it, so every YAML spelling of a
/// list arrives here as the same text: a bare scalar (`md.create`), a flow
/// sequence (`[md.create, md.edit]`, multi-line joined) and a block sequence
/// (rendered to flow form) are indistinguishable by the time they reach this
/// function. Items separate on comma, space or tab; a surrounding bracket pair
/// is stripped once; quotes are trimmed off the whole value and off each item.
///
/// # Why it lives here, and why there is exactly one
/// `caps:` had two readers and they disagreed in OPPOSITE directions, each
/// measured in production: the policy plane's `yaml_serde` sequence accepted
/// the flow and block spellings and refused a plain scalar, while the run
/// plane's `CapSet::parse` accepted a plain scalar, faulted `invalid
/// capability '[md.create'` on a flow sequence (card
/// `caps-flow-sequence-faults-at-run-plane`) and read a block sequence as the
/// EMPTY STRING — silently replacing a page's declared caps with an explicit
/// read-only grant. This is the same shape [`fm_tags`] was written for after
/// `policy`'s independent `yaml_serde` parse and the sql projection disagreed
/// about a block-form `tags:` (card `tag-all-block-form-blindness`): one key,
/// one reader, or the two drift.
///
/// A token is NOT validated here — the two planes have different
/// vocabularies (`policy` names descriptor kinds, `run` names verbs optionally
/// scoped by a path glob), and that difference is legitimate. Only the
/// spelling is shared, so only the spelling is here.
///
/// Splitting on whitespace applies to every item on both planes, including the
/// items of a real YAML sequence: `[md.create md.edit]` names two caps
/// wherever it is written. The alternative — splitting a scalar but not a
/// sequence item — is how two spellings of one declaration come to mean
/// different things again.
#[must_use]
pub fn parse_caps_list(value: &str) -> Vec<String> {
    let text = value.trim().trim_matches(['"', '\'']).trim();
    let inner = text
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(text);
    inner
        .split([',', ' ', '\t'])
        .filter_map(|item| {
            let s = item.trim().trim_matches(['"', '\'']).trim();
            (!s.is_empty()).then(|| s.to_string())
        })
        .collect()
}

/// The capability list one frontmatter key DECLARES, read off the frontmatter
/// BLOCK — [`fm_value`] for the shape, [`parse_caps_list`] for the tokens.
///
/// `None` is *not declared*: the key is absent, or the key line is bare and no
/// block sequence follows it. The engine never invents `[]` for a bare key
/// ([`fm_value`]), and neither does this — `caps:` with nothing after it is a
/// typo, and both planes are entitled to say so. `Some(vec![])` is the
/// DECLARED empty grant (`caps: []`): explicit read-only, a different
/// statement by the author.
///
/// Key-parameterized like [`fm_tags`]: the run plane reads the same grammar
/// under `caps`, `task.<name>.caps` and `run.caps.<pattern>`.
///
/// `caps: ""` IS a declaration — the author wrote a value and the value is
/// empty. Only a key line carrying nothing at all declares nothing, and
/// [`fm_value`] serves both as `Some("")`, so the two are told apart by
/// [`fm_is_quoted_scalar`] rather than by the served text.
#[must_use]
pub fn fm_caps(block: &str, key: &str) -> Option<Vec<String>> {
    let value = fm_value(block, key)?;
    if value.trim().is_empty() && !fm_is_quoted_scalar(block, key) {
        return None;
    }
    Some(parse_caps_list(&value))
}

/// **Did this key's line carry a QUOTED scalar?** — the question that tells an
/// author's explicit empty value (`key: ""`) apart from a key line that
/// carries nothing, which [`fm_value`] serves identically as `Some("")`.
///
/// The same shape as [`fm_is_block_scalar`], and for the same reason: the fact
/// lives on the key LINE, which the served value has already thrown away.
fn fm_is_quoted_scalar(block: &str, key: &str) -> bool {
    let lines: Vec<&str> = block.lines().collect();
    fm_key_line(&lines, key).is_some_and(|(_, remainder)| {
        block_header(remainder).is_none()
            && matches!(scalar::decode(remainder), scalar::Scalar::Quoted(_))
    })
}

/// [`fm_caps`] for a seam holding a whole [`Document`] — the run plane's
/// position, which reads caps off a parsed page rather than off raw bytes.
///
/// The block bytes are the point, for the reason [`fm_doc_publish`] states:
/// [`YamlMap`] has already thrown the key LINE away, so a block sequence read
/// off the map alone is the empty string.
#[must_use]
pub fn fm_doc_caps(doc: &Document, key: &str) -> Option<Vec<String>> {
    let fm = find_frontmatter(&doc.root)?;
    let block = doc.raw.get(fm.span.clone()).unwrap_or_default();
    fm_caps(block, key)
}

/// Every frontmatter key at the block's top level, in document order — the
/// companion [`fm_doc_caps`] needs when the KEYS are a pattern (`run.caps.*`)
/// rather than a fixed name, so a caller never has to reach into [`YamlMap`]
/// for names and then read values from somewhere else.
#[must_use]
pub fn fm_doc_keys(doc: &Document) -> Vec<String> {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return Vec::new();
    };
    let NodeKind::Frontmatter { map } = &fm.kind else {
        return Vec::new();
    };
    map.keys().map(str::to_owned).collect()
}

/// A `---` fence line.
fn is_fm_fence(line: &str) -> bool {
    line.trim() == "---"
}

/// Does this text spell a flow sequence (`[…]`)? The one question that decides
/// whether decoded quoting hid a LIST or a string (§ A.6 value plane).
fn is_flow_list(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('[') && t.ends_with(']')
}

/// The first top-level `key:` line in a frontmatter block: its index and the
/// remainder after the colon. Column-0, first-colon, quote-trimmed key,
/// first occurrence wins — the same rule [`parse_frontmatter`] indexes by, so
/// the tag lane and the keys lane can never disagree about which line is the
/// `tags:` line.
fn fm_key_line<'a>(lines: &[&'a str], key: &str) -> Option<(usize, &'a str)> {
    lines.iter().enumerate().find_map(|(i, line)| {
        let trimmed = line.trim();
        if is_fm_fence(line) || trimmed.is_empty() || line.starts_with([' ', '\t']) {
            return None;
        }
        if trimmed.starts_with('#') || fm_is_col0_item(line) {
            return None;
        }
        let colon = line.find(':')?;
        if line[..colon].trim().trim_matches(['"', '\'']) == key {
            Some((i, &line[colon + 1..]))
        } else {
            None
        }
    })
}

/// The domain configuration page path (`meridian/domain.md`), shared so
/// `model`, `fs`, and `view` speak one spelling.
pub const DOMAIN_CONFIG_PATH: &str = "meridian/domain.md";

/// Normalize already-decoded secondary-place prefix text (no comment stripping
/// or quote peeling — callers decode YAML syntax first so quoted `#` stays).
fn normalize_secondary_prefix_decoded(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() || segs.iter().any(|s| *s == "." || *s == "..") {
        return None;
    }
    let mut prefix = segs.join("/");
    prefix.push('/');
    Some(prefix)
}

/// Decode one YAML item (strip unquoted `#` comment, then `scalar::decode`)
/// and normalize it as a secondary-place prefix.
fn parse_secondary_item(raw: &str) -> Option<String> {
    let uncommented = strip_yaml_comment(raw, YamlScanMode::Scalar).trim();
    if uncommented.is_empty() {
        return None;
    }
    match scalar::decode(uncommented) {
        scalar::Scalar::Quoted(decoded) => normalize_secondary_prefix_decoded(&decoded),
        scalar::Scalar::Plain(plain) => normalize_secondary_prefix_decoded(plain),
    }
}

/// Parse raw YAML item tokens into normalized, sorted, deduplicated secondary
/// prefixes. Used only by YAML readers; already-decoded slices go through
/// [`normalize_secondary_prefixes`].
fn parse_secondary_items<I, S>(items: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = items
        .into_iter()
        .filter_map(|raw| parse_secondary_item(raw.as_ref()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Normalize already-decoded secondary-place prefixes: trim whitespace and
/// leading or trailing `/`, drop empty or `.`/`..`-bearing entries, append a
/// single `/` for whole-segment prefix matching, sort and deduplicate.
/// Idempotent: never re-strips `#` or quotes from decoded prefix strings.
#[must_use]
pub fn normalize_secondary_prefixes<I, S>(prefixes: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = prefixes
        .into_iter()
        .filter_map(|raw| normalize_secondary_prefix_decoded(raw.as_ref()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Parse `secondary:` from a frontmatter block or bare YAML config text into
/// normalized secondary-place prefixes. Shares [`fm_flow_join`],
/// [`fm_flow_below`], and [`fm_block_items`] with [`fm_value`] so SQL
/// `frontmatter.value`, `model`, `fs::domain`, and `view::store` never diverge.
#[must_use]
pub fn parse_secondary_prefixes_yaml(yaml: &str) -> Vec<String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let Some((at, remainder)) = fm_key_line(&lines, "secondary") else {
        return Vec::new();
    };
    let remainder = if remainder.trim_start().starts_with('[') {
        strip_yaml_comment(remainder, YamlScanMode::Flow)
    } else {
        strip_yaml_comment(remainder, YamlScanMode::Scalar)
    };
    if let scalar::Scalar::Quoted(one) = scalar::decode(remainder)
        && !is_flow_list(&one)
    {
        return normalize_secondary_prefix_decoded(&one)
            .into_iter()
            .collect();
    }
    let value = fm_flow_join(&lines, at, scalar::text(remainder));
    if !value.trim().is_empty() {
        return parse_secondary_value(&value);
    }
    if let Some(flow) = fm_flow_below(&lines, at) {
        return parse_secondary_value(&flow);
    }
    parse_secondary_items(fm_block_items(&lines, at))
}

#[derive(Clone, Copy)]
enum YamlScanMode {
    /// Flow sequence line (`[a, b]`, continuation lines): quotes open only at
    /// item start (index 0 or after `[` / `,` + spaces); `#` comments strip
    /// after `]`, after an item token, or at item start when `#` is followed
    /// by space/tab/EOL (preserving Obsidian flow `#tag` items like `[#a, #b]`).
    Flow,
    /// Single scalar / key remainder: quotes open only at leading token start;
    /// `#` at index 0 or preceded by space/tab outside quotes is a comment.
    Scalar,
    /// Block sequence item text (`- <item>`): quotes open only at leading token
    /// start; preserves leading `#tag` at index 0 while stripping trailing
    /// ` # ...` preceded by space/tab outside quotes.
    BlockItem,
}

/// Shared single-pass YAML quote/escape scanner:
/// - Double quotes open only at item/scalar start and honor `\.` escapes.
/// - Single quotes open only at item/scalar start and honor `''` escapes.
/// - Mid-token apostrophes/quotes (`Bob's Note`, `team's-past/`) stay plain.
///
/// Calls `on_unquoted(idx, byte, expect_item_start, after_close)` for each
/// unquoted byte and returns `Some(idx)` when the callback signals a match.
fn scan_yaml_unquoted(
    line: &str,
    flow_delimiters: bool,
    mut on_unquoted: impl FnMut(usize, u8, bool, bool) -> bool,
) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut quote = 0u8;
    let mut expect_item_start = true;
    let mut after_close = false;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != 0 {
            if quote == b'"' && c == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if quote == b'\'' && c == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if expect_item_start && (c == b'"' || c == b'\'') {
            quote = c;
            expect_item_start = false;
            i += 1;
            continue;
        }
        if on_unquoted(i, c, expect_item_start, after_close) {
            return Some(i);
        }
        if flow_delimiters && matches!(c, b'[' | b',') && !after_close {
            expect_item_start = true;
        } else if flow_delimiters && c == b']' {
            after_close = true;
            expect_item_start = false;
        } else if !matches!(c, b' ' | b'\t') {
            expect_item_start = false;
        }
        i += 1;
    }
    None
}

/// Return the slice of `line` before an unquoted YAML `#` comment according to
/// `mode`.
fn strip_yaml_comment(line: &str, mode: YamlScanMode) -> &str {
    let bytes = line.as_bytes();
    let flow = matches!(mode, YamlScanMode::Flow);
    let cut = scan_yaml_unquoted(line, flow, |i, c, expect_item_start, after_close| {
        if c != b'#' {
            return false;
        }
        let preceded_by_ws = i > 0 && matches!(bytes[i - 1], b' ' | b'\t');
        match mode {
            YamlScanMode::Scalar => i == 0 || preceded_by_ws,
            YamlScanMode::BlockItem => preceded_by_ws,
            YamlScanMode::Flow => {
                if after_close {
                    return i == 0 || preceded_by_ws;
                }
                if !(i == 0 || preceded_by_ws) {
                    return false;
                }
                if expect_item_start {
                    bytes.get(i + 1).is_none_or(|b| matches!(b, b' ' | b'\t'))
                } else {
                    true
                }
            }
        }
    });
    cut.map_or(line, |idx| &line[..idx])
}

/// Index of the first `needle` byte outside single or double quotes in a flow
/// sequence line.
fn find_unquoted_byte(line: &str, needle: u8) -> Option<usize> {
    scan_yaml_unquoted(line, true, |_, c, _, _| c == needle)
}

/// Whether `line` contains `needle` outside single or double quotes in a flow
/// sequence line.
fn has_unquoted_byte(line: &str, needle: u8) -> bool {
    find_unquoted_byte(line, needle).is_some()
}

/// Parse a `secondary:` value string (bare scalar or flow list `[a/, b/]`) into
/// normalized secondary-place prefixes — matches what [`fm_value`] stores in
/// SQL `frontmatter.value`.
#[must_use]
pub fn parse_secondary_value(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(close) = find_unquoted_byte(rest, b']') {
            &rest[..close]
        } else {
            strip_yaml_comment(rest, YamlScanMode::Flow).trim()
        }
    } else {
        strip_yaml_comment(trimmed, YamlScanMode::Scalar).trim()
    };
    let mut items = Vec::new();
    let mut start = 0usize;
    scan_yaml_unquoted(inner, true, |i, c, _, _| {
        if c == b',' {
            items.push(&inner[start..i]);
            start = i + 1;
        }
        false
    });
    items.push(&inner[start..]);
    parse_secondary_items(items)
}

/// Extract normalized secondary-place prefixes from a parsed
/// [`DOMAIN_CONFIG_PATH`] document.
#[must_use]
pub fn secondary_prefixes_from_doc(doc: &Document) -> Vec<String> {
    let Some(fm) = find_frontmatter(&doc.root) else {
        return Vec::new();
    };
    parse_secondary_prefixes_yaml(&doc.raw[fm.span.clone()])
}

/// The revision of stage 1's candidate and pick rule ([`pick_source_relative`]).
/// Bump it with ANY change to which file a link resolves to: the sql drawer
/// stores `link.dest_path` pinned to the source file's fingerprint, which a
/// resolver change never moves, so only a fresh drawer serves the new pick.
/// `cache`'s drawer version segment carries it (`<ver>-<salt>-r<RESOLVE_REV>`),
/// so the bump alone cold-starts every drawer (`wire-contract.md` §4.5).
///
/// `1`: the exact-directory sibling pick (#283) — a candidate merely beneath
/// the source's directory, or under a directory sharing its prefix bytes, is no
/// longer a sibling (card `mrd-sql-cache-key`). Declared `secondary:` prefix
/// yielding (U27) stays at `1` so existing `-r1` drawers for workspaces without
/// `secondary:` stay warm; `SqlStore` tracks committed `secondary:` prefixes in
/// append-only `hist.secondary_prefixes` and incrementally reprojects colliding
/// targets when `secondary:` is present or changes.
pub const RESOLVE_REV: u32 = 1;

/// Source-relative shortest-unambiguous pick over stage-1 candidates: prefer a
/// candidate in exactly the source's directory (a sibling — never a candidate
/// merely beneath that directory, and never one under a directory whose name
/// shares the prefix bytes), then the shortest path, then the lexicographically
/// first. A root-level source's siblings are the root-level candidates.
fn pick_source_relative(candidates: &[String], from: &str) -> Option<String> {
    let from_dir = dir_of(from);
    candidates
        .iter()
        .min_by(|a, b| {
            let a_same = dir_of(a) == from_dir;
            let b_same = dir_of(b) == from_dir;
            b_same
                .cmp(&a_same)
                .then(a.len().cmp(&b.len()))
                .then(a.cmp(b))
        })
        .cloned()
}

/// The directory a vault path sits in; `None` at the vault root.
fn dir_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(dir, _)| dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The §0.3 fixture `notes/plan.md` at S0 (136 bytes, LF, trailing newline).
    const PLAN_S0: &str = "---\ntitle: Plan\n---\n# Goals\n\nShip the contract.\n\n## Q3\n\nship by August\n\n## Q4\n\n- item one\n- see [[2026-07-18]]\n- blocked on [[roadmap]]\n";

    fn build_plan() -> Document {
        let raw = PLAN_S0.to_string();
        build(raw.clone(), syntax::parse(&raw))
    }

    fn find<'a>(node: &'a Node, pred: &dyn Fn(&Node) -> bool) -> Option<&'a Node> {
        if pred(node) {
            return Some(node);
        }
        node.children.iter().find_map(|c| find(c, pred))
    }

    /// A subpath linkpath (`a/b`) resolves to the path ending in `a/b.md`, not to
    /// an unrelated file sharing the basename `b` — getFirstLinkpathDest honors
    /// the subdirs (§4.5).
    #[test]
    fn resolve_linkpath_honors_subpath_over_basename_collision() {
        let mut index = CorpusIndex::new();
        let empty = build(String::new(), syntax::parse(""));
        for p in [
            "sources/caveman.md",
            "effects/skills/caveman.md",
            "domains/agents/skills/caveman.md",
            "sources/git/caveman/CAVEMAN.md",
        ] {
            index.insert(p, &empty);
        }
        assert_eq!(
            index.resolve_linkpath("caveman/CAVEMAN", "effects/skills/caveman.md"),
            Some("sources/git/caveman/CAVEMAN.md".to_string()),
            "the subpath qualifier selects the path ending in caveman/CAVEMAN.md",
        );
        assert!(
            index
                .resolve_linkpath("caveman", "effects/skills/caveman.md")
                .is_some(),
            "a bare basename still resolves (source-relative pick over the set)",
        );
        assert_eq!(
            index.resolve_linkpath("nowhere/caveman", "sources/caveman.md"),
            None,
            "a missed subpath qualifier dangles — never a bare-basename pick",
        );
    }

    /// The subdir qualifier matches on whole segments, in either byte class:
    /// a directory whose name merely ENDS with the qualifier's first segment
    /// (`xcaveman/` for `caveman/…`) is a different address. The published
    /// candidate set and the pick come from one rule.
    #[test]
    fn subpath_qualifier_matches_whole_segments_only() {
        let mut index = CorpusIndex::new();
        let empty = build(String::new(), syntax::parse(""));
        for p in [
            "sources/git/caveman/CAVEMAN.md",
            "sources/git/xcaveman/CAVEMAN.md",
            "notes/Ünïcode/Card.md",
            "notes/xÜnïcode/Card.md",
            "Card.md",
        ] {
            index.insert(p, &empty);
        }
        for (linkpath, want) in [
            ("caveman/CAVEMAN", "sources/git/caveman/CAVEMAN.md"),
            ("ünïcode/card", "notes/Ünïcode/Card.md"),
            ("ÜNÏCODE/CARD.md", "notes/Ünïcode/Card.md"),
        ] {
            assert_eq!(
                index.linkpath_candidates(linkpath),
                vec![want.to_string()],
                "{linkpath}: the set holds the whole-segment match alone",
            );
            assert_eq!(
                index.resolve_linkpath(linkpath, "elsewhere/from.md"),
                Some(want.to_string()),
                "{linkpath}: the pick is over that set",
            );
        }

        for (path, qualified, want) in [
            ("a/b.md", "a/b.md", true),
            ("A/B.md", "a/b.md", true),
            ("c/a/b.md", "a/b.md", true),
            ("ca/b.md", "a/b.md", false),
            ("b.md", "a/b.md", false),
            ("Ü/b.md", "ü/b.md", true),
            ("c/Ü/b.md", "ü/b.md", true),
            ("cÜ/b.md", "ü/b.md", false),
            ("a/b.md", "ü/b.md", false),
        ] {
            assert_eq!(
                matches_qualified_path(path, qualified),
                want,
                "{path} against {qualified}"
            );
        }
    }

    /// A subdir-qualified linkpath whose path exists nowhere stays DANGLING —
    /// stage 1 never adopts a bare-basename match for a missed qualifier
    /// (unresolved is first-class, §4.5). Live finding p1-fuzzy-resolve
    /// 2026-08-18 on `820d65e95`: the old degradation resolved
    /// `[[agents/zz9qq7xx/CARD]]` (nonexistent) onto the real home
    /// `agents/ef1dc8e4/CARD.md`, whose `mrd rm` then refused on the phantom
    /// inbound edge; a fictitious target written inside a CARD resolved back
    /// onto the source CARD itself.
    #[test]
    fn missed_subpath_qualifier_dangles_instead_of_adopting_basename() {
        let mut index = CorpusIndex::new();
        let empty = build(String::new(), syntax::parse(""));
        for p in ["agents/ef1dc8e4/CARD.md", "agents/03576ba4/CARD.md"] {
            index.insert(p, &empty);
        }
        assert_eq!(
            index.resolve_linkpath("agents/zz9qq7xx/CARD", "agents/ef1dc8e4/NOTE.md"),
            None,
            "a nonexistent qualified target never adopts a foreign real home",
        );
        assert_eq!(
            index.resolve_linkpath("agents/nonexist7777/CARD", "agents/03576ba4/CARD.md"),
            None,
            "a fictitious qualified target never resolves back onto its source",
        );
        assert_eq!(
            index.resolve_linkpath("agents/03576ba4/CARD", "agents/ef1dc8e4/NOTE.md"),
            Some("agents/03576ba4/CARD.md".to_string()),
            "a real qualified spelling keeps resolving",
        );
        assert_eq!(
            index.resolve_linkpath("Agents/03576ba4/card", "agents/ef1dc8e4/NOTE.md"),
            Some("agents/03576ba4/CARD.md".to_string()),
            "case tolerance on the qualifier stays (§4.5 stage 1)",
        );
        assert_eq!(
            index.resolve_linkpath("CARD", "agents/ef1dc8e4/NOTE.md"),
            Some("agents/ef1dc8e4/CARD.md".to_string()),
            "a bare basename still resolves source-relative",
        );
    }

    /// The pick's first key is "in exactly the source's directory". It was a
    /// string-prefix test on the source's directory, so from `inbox/INBOX.md`
    /// (`from_dir = "inbox"`) a twin anywhere beneath `inbox/` beat the
    /// nine-byte root page: home-wiki 2026-09-25, `[[SCHEMA]]` written in
    /// `inbox/INBOX.md` resolved to
    /// `inbox/scraped/claude-api/bundled-2.1.280/shared/evals/report/SCHEMA.md`
    /// while the same spelling from `inbox/_unstaged/…` and every other folder
    /// reached `SCHEMA.md`. Ruled 2026-09-25: a bare basename prefers the root
    /// / shortest path, matching Obsidian; a true sibling still wins.
    #[test]
    fn same_directory_means_exactly_the_source_directory_not_a_prefix() {
        let mut index = CorpusIndex::new();
        let empty = build(String::new(), syntax::parse(""));
        for p in [
            "SCHEMA.md",
            "inbox/scraped/claude-api/bundled-2.1.280/shared/evals/report/SCHEMA.md",
            "inbox/y.md",
            "other/y.md",
            "inboxes/z.md",
            "z.md",
        ] {
            index.insert(p, &empty);
        }
        assert_eq!(
            index.resolve_linkpath("SCHEMA", "inbox/INBOX.md"),
            Some("SCHEMA.md".to_string()),
            "a twin beneath the source's directory is not a sibling; the root wins",
        );
        assert_eq!(
            index.resolve_linkpath("SCHEMA", "inbox/_unstaged/x.md"),
            Some("SCHEMA.md".to_string()),
            "the answer no longer depends on which inbox/ folder the source sits in",
        );
        assert_eq!(
            index.resolve_linkpath("y", "inbox/x.md"),
            Some("inbox/y.md".to_string()),
            "a sibling in exactly the source's directory beats an equal-length path",
        );
        assert_eq!(
            index.resolve_linkpath("z", "inbox/x.md"),
            Some("z.md".to_string()),
            "a directory sharing the prefix bytes (inboxes/) is not the source's",
        );
    }

    /// The defect this parser exists to close: a YAML block sequence carries
    /// its items on lines the flat parse never reads, so a map-only reading
    /// answered "no tags" for a page that plainly declares two.
    #[test]
    fn a_block_sequence_yields_its_items() {
        let block = "---\nstatus: approved\ntags:\n  - type/decision\n  \
                     - topic/doc-system\ntier: golden\n---";
        assert_eq!(
            fm_tags(block, "tags"),
            vec!["type/decision", "topic/doc-system"],
        );
        // The same page through the flat parse: the key line's remainder is
        // empty, which is exactly why the map alone cannot answer this.
        let doc = build(
            format!("{block}\n\n# H\n"),
            syntax::parse(&format!("{block}\n\n# H\n")),
        );
        let NodeKind::Frontmatter { map } = &find_frontmatter(&doc.root).unwrap().kind else {
            panic!("frontmatter node");
        };
        assert_eq!(
            map.0
                .iter()
                .find(|(k, _)| k == "tags")
                .map(|(_, v)| v.as_str()),
            Some(""),
            "the map's value is empty — the items are on other lines",
        );
    }

    /// Flow and scalar spellings keep working, and the stored spelling is
    /// trimmed, unquoted, `#`-stripped, case PRESERVED.
    #[test]
    fn flow_and_scalar_spellings_are_unchanged() {
        assert_eq!(
            fm_tags("---\ntags: [type/agent, type/task]\n---", "tags"),
            vec!["type/agent", "type/task"],
        );
        assert_eq!(fm_tags("tags: rules/hook", "tags"), vec!["rules/hook"]);
        assert_eq!(
            fm_tags("tags: ['#foo', \"Bar\"]", "tags"),
            vec!["foo", "Bar"],
            "quotes and the hash go; case stays — a tag is not a resolution key",
        );
    }

    /// A QUOTED scalar is one tag whatever it contains. `scalar::Scalar`'s own
    /// law — "Quoted is a STRING in every schema" — and the YAML reading agree;
    /// the parser this replaced split it on the comma and invented a tag.
    #[test]
    fn a_quoted_scalar_is_one_tag_even_with_a_comma() {
        assert_eq!(fm_tags("tags: \"a, b\"", "tags"), vec!["a, b"]);
        assert_eq!(
            fm_tags("tags: 'rules/hook, x'", "tags"),
            vec!["rules/hook, x"]
        );
        assert_eq!(
            fm_tags("tags: a, b", "tags"),
            vec!["a", "b"],
            "unquoted, the comma still separates",
        );
        assert_eq!(
            fm_tags("tags: \"[type/task, domain/x]\"", "tags"),
            vec!["type/task", "domain/x"],
            "a whole-value-quoted FLOW LIST is still a list — § A.6 decodes the \
             transport quoting first (view a6_value_decode gate)",
        );
    }

    /// Empty is empty, and only the named key answers.
    #[test]
    fn absent_empty_and_wrong_key_are_no_tags() {
        assert_eq!(fm_tags("---\ntitle: x\n---", "tags"), [] as [String; 0]);
        assert_eq!(fm_tags("---\ntags:\n---", "tags"), [] as [String; 0]);
        assert_eq!(fm_tags("---\ntags: []\n---", "tags"), [] as [String; 0]);
        assert_eq!(fm_tags("---\ntags: [a]\n---", "tag"), [] as [String; 0]);
        assert_eq!(fm_tags("---\ntag: a\ntags: [b]\n---", "tag"), vec!["a"]);
    }

    /// A block sequence ends at the next key, tolerates comments and blank
    /// lines, and refuses to guess at an indented shape that is not an item.
    #[test]
    fn a_block_sequence_ends_where_the_shape_does() {
        assert_eq!(
            fm_tags("tags:\n  # a note\n\n  - a\n  - b\nnext: 1\n  - c", "tags"),
            vec!["a", "b"],
            "comments and blanks are skipped; the column-0 key ends it",
        );
        assert_eq!(
            fm_tags("tags:\n  - a\n  nested:\n    - b\n", "tags"),
            vec!["a"],
            "an indented non-item stops the walk rather than guessing",
        );
    }

    /// A flow sequence broken across lines still closes.
    #[test]
    fn a_multiline_flow_sequence_joins() {
        assert_eq!(
            fm_tags("tags: [a,\n  b]\nnext: 1\n", "tags"),
            vec!["a", "b"],
        );
        assert_eq!(
            fm_tags("tags: [a,\nnext: 1\n", "tags"),
            vec!["a"],
            "an unclosed sequence serves what it opened, never the next key",
        );
    }

    /// The generic value lane (§ A.6.1′): a block sequence under ANY key
    /// renders as the flow-style text it spells, items verbatim — the 50/50
    /// `agents:` rows on the fleet corpus (card `fm-block-list-sql-empty`).
    #[test]
    fn fm_value_renders_a_block_sequence_as_flow_text() {
        let block = "---\nrole: worker\nagents:\n  - 75fbab63\n  - 98cd905e\n  \
                     - d6e4a57a\ncreated: 2026-08-21\n---";
        assert_eq!(
            fm_value(block, "agents").as_deref(),
            Some("[75fbab63, 98cd905e, d6e4a57a]"),
        );
        assert_eq!(fm_value(block, "role").as_deref(), Some("worker"));
        assert_eq!(fm_value(block, "created").as_deref(), Some("2026-08-21"));
        assert_eq!(fm_value(block, "missing"), None, "an absent key is None");
        // Spelling is kept: the item lanes decide what to strip, the value
        // lane serves what the flow form would have carried verbatim.
        assert_eq!(
            fm_value("handoff-to:\n  - \"[[a]]\"\n  - '[[b]]'\n", "handoff-to").as_deref(),
            Some("[\"[[a]]\", '[[b]]']"),
        );
    }

    /// The shapes beside the block list are unchanged: flow, empty flow,
    /// scalar, quoted, multi-line flow — and a bare key is `""`, never `[]`.
    #[test]
    fn fm_value_leaves_every_other_shape_as_it_was() {
        let block = "flow: [a, b]\nempty: []\nscalar: a\nbare:\nquoted: \"[a, b]\"\n\
                     q: 'it''s'\nsplit: [a,\n  b]\nnext: 1\n";
        assert_eq!(fm_value(block, "flow").as_deref(), Some("[a, b]"));
        assert_eq!(fm_value(block, "empty").as_deref(), Some("[]"));
        assert_eq!(fm_value(block, "scalar").as_deref(), Some("a"));
        assert_eq!(fm_value(block, "bare").as_deref(), Some(""));
        assert_eq!(fm_value(block, "quoted").as_deref(), Some("[a, b]"));
        assert_eq!(fm_value(block, "q").as_deref(), Some("it's"));
        assert_eq!(fm_value(block, "split").as_deref(), Some("[a, b]"));
        assert_eq!(fm_value(block, "next").as_deref(), Some("1"));
    }

    /// The value lane and the tag lane share one block walk, so they agree on
    /// where a sequence ends: comments and blanks skipped, an indented
    /// non-item stops it, the next key stops it.
    #[test]
    fn fm_value_and_fm_tags_end_a_sequence_at_the_same_line() {
        let block = "tags:\n  # a note\n\n  - a\n  - b\nnext: 1\n  - c";
        assert_eq!(fm_value(block, "tags").as_deref(), Some("[a, b]"));
        assert_eq!(fm_tags(block, "tags"), vec!["a", "b"]);
        let nested = "agents:\n  - a\n  nested:\n    - b\n";
        assert_eq!(fm_value(nested, "agents").as_deref(), Some("[a]"));
        assert_eq!(fm_tags(nested, "agents"), vec!["a"]);
    }

    /// A block sequence may sit at its key's own column. The value lane, the
    /// tag lane, the key's grain and the key set all read it that way, and a
    /// column-0 `- ` line is never a key, whatever follows its marker.
    #[test]
    fn a_column_zero_sequence_is_its_keys_value() {
        let block = "---\ntags:\n- type/a\n- status/bogus\nsource:\n- http://x\nnext: 1\n---";
        assert_eq!(
            fm_value(block, "tags").as_deref(),
            Some("[type/a, status/bogus]")
        );
        assert_eq!(fm_tags(block, "tags"), vec!["type/a", "status/bogus"]);
        assert_eq!(fm_value(block, "source").as_deref(), Some("[http://x]"));
        assert_eq!(fm_value(block, "next").as_deref(), Some("1"));
        assert_eq!(fm_value(block, "- http"), None, "an item line is no key");

        let raw = format!("{block}\n# T\n");
        let doc = build(raw.clone(), syntax::parse(&raw));
        let NodeKind::Frontmatter { map } = &find_frontmatter(&doc.root).expect("fm").kind else {
            panic!("frontmatter node");
        };
        let keys: Vec<&str> = map.0.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["tags", "source", "next"]);
        let tags = resolve(&doc, &Ref::FmKey("tags".to_string())).expect("tags");
        assert_eq!(&raw[tags.span], "tags:\n- type/a\n- status/bogus");
    }

    /// The value below a value-less key, in the shapes YAML admits there: a
    /// flow list opening on the next line, and a bare `-` whose value sits on
    /// the lines indented past it. A bare `-` with nothing below is a null
    /// entry and renders nothing; `-foo` and `-<TAB>x` are no entries.
    #[test]
    fn values_below_the_key_line() {
        let flow = "tags:\n  [a, b]\nsplit:\n  [c,\n   d]\nnext: 1\n";
        assert_eq!(fm_value(flow, "tags").as_deref(), Some("[a, b]"));
        assert_eq!(fm_tags(flow, "tags"), vec!["a", "b"]);
        assert_eq!(fm_value(flow, "split").as_deref(), Some("[c, d]"));

        let dash = "tags:\n  - type/a\n  -\n    type/reference\n  -\nnext: 1\n";
        assert_eq!(
            fm_value(dash, "tags").as_deref(),
            Some("[type/a, type/reference]")
        );
        assert_eq!(fm_tags(dash, "tags"), vec!["type/a", "type/reference"]);

        assert_eq!(fm_value("tags:\n  -\tx\n", "tags").as_deref(), Some(""));
        assert_eq!(fm_value("tags:\n  -foo\n", "tags").as_deref(), Some(""));
        assert_eq!(fm_tags("tags:\n-\tx\n", "tags"), [] as [String; 0]);
    }

    /// A comment after `key:` is not the key's value: the value is the block
    /// below it, or nothing.
    #[test]
    fn a_comment_after_the_key_is_not_its_value() {
        let block = "tags: # schema tag first\n  - a\nnote: # nothing here\nnext: 1\n";
        assert_eq!(fm_value(block, "tags").as_deref(), Some("[a]"));
        assert_eq!(fm_tags(block, "tags"), vec!["a"]);
        assert_eq!(fm_value(block, "note").as_deref(), Some(""));
        assert_eq!(fm_tags(block, "note"), [] as [String; 0]);
    }

    /// Both spellings of the block reach the same answer: `view` holds the
    /// Frontmatter node span (fence-to-fence), `policy` holds the interior.
    #[test]
    fn fence_to_fence_and_interior_agree() {
        let interior = "tags:\n  - a\n  - b\n";
        let fenced = format!("---\n{interior}---");
        assert_eq!(fm_tags(interior, "tags"), fm_tags(&fenced, "tags"));
        assert_eq!(fm_tags(interior, "tags"), vec!["a", "b"]);
    }

    /// A slash-bearing frontmatter alias answers by exact full-spelling match
    /// even when the spelling matches no path — alias resolution is a name
    /// match, not a path walk, so the dangling rule for missed qualifiers
    /// does not swallow it.
    #[test]
    fn slash_bearing_alias_resolves_when_no_path_matches() {
        let mut index = CorpusIndex::new();
        let raw = "---\naliases: [agents/x/card]\n---\nbody\n".to_string();
        let aliased = build(raw.clone(), syntax::parse(&raw));
        index.insert("foo/bar.md", &aliased);
        let empty = build(String::new(), syntax::parse(""));
        index.insert("agents/real/CARD.md", &empty);
        assert_eq!(
            index.resolve_linkpath("agents/x/card", "notes/from.md"),
            Some("foo/bar.md".to_string()),
            "the exact alias answers even though basename candidates exist \
             and the path qualifier matches none of them",
        );
        assert_eq!(
            index.resolve_linkpath("agents/x/nothing", "notes/from.md"),
            None,
            "no path, no alias — dangling",
        );
    }

    #[test]
    fn frontmatter_node_is_fence_to_fence_terminator_inclusive() {
        // §18 row 3: [0,20], not syntax's trimmed [0,19).
        assert_eq!(PLAN_S0.len(), 136);
        let doc = build_plan();
        let fm = find(&doc.root, &|n| {
            matches!(n.kind, NodeKind::Frontmatter { .. })
        })
        .expect("frontmatter node");
        assert_eq!(fm.span, 0..20, "fence-to-fence, terminator-inclusive");
        assert_eq!(&doc.raw[fm.span.clone()], "---\ntitle: Plan\n---\n");
        assert_eq!(fm.node_rev.0, "26796ebec5d0bf1a");
        let NodeKind::Frontmatter { map } = &fm.kind else {
            unreachable!()
        };
        assert_eq!(
            map.0
                .iter()
                .find_map(|(k, v)| (k == "title").then_some(v.as_str())),
            Some("Plan")
        );
    }

    #[test]
    fn root_node_rev_equals_file_rev_over_whole_file_bytes() {
        // file_rev is defined over whole-file bytes, independent of tree shape.
        let doc = build_plan();
        let independent = blake3::hash(doc.raw.as_bytes()).to_hex().as_str()[..16].to_string();
        assert_eq!(independent, "e3c4acaceb75b907", "oracle file_rev(plan_v0)");
        assert_eq!(doc.root.node_rev.0, independent);
        assert_eq!(doc.root.span, 0..136);
    }

    #[test]
    fn sections_nest_by_level_with_hpath_chains() {
        let doc = build_plan();
        let goals = find(&doc.root, &|n| {
            matches!(&n.kind, NodeKind::Section { heading_text, .. } if heading_text == "Goals")
        })
        .expect("Goals section");
        assert_eq!(goals.span, 20..136, "L1 section runs to EOF (Q3/Q4 deeper)");
        assert_eq!(goals.node_rev.0, "a6665baff294bd04");
        assert_eq!(goals.hpath_owned(), Some(vec!["Goals".to_string()]));
        // Q3 and Q4 are children of Goals (level nesting), not siblings.
        let q3 = goals
            .children
            .iter()
            .find(|n| matches!(&n.kind, NodeKind::Section { heading_text, .. } if heading_text == "Q3"))
            .expect("Q3 under Goals");
        assert_eq!(q3.span, 49..72);
        assert_eq!(q3.node_rev.0, "33d5b0e1b27cb48b");
        assert_eq!(
            q3.hpath_owned(),
            Some(vec!["Goals".to_string(), "Q3".to_string()])
        );
    }

    #[test]
    fn a_section_shares_its_chain_with_every_node_it_governs() {
        let raw = "# Goals\n\n## Q3\n\ntext [[a]] `b`\n\n- [ ] task #t\n";
        let doc = build(raw.to_owned(), syntax::parse(raw));
        let goals = &doc.root.children[0];
        let q3 = goals
            .children
            .iter()
            .find(|n| matches!(&n.kind, NodeKind::Section { .. }))
            .expect("Q3 under Goals");
        let chain = q3.hpath.as_ref().expect("Q3 chain");
        // Q3's chain holds Goals' segment, not a copy of its text.
        assert!(Arc::ptr_eq(
            &chain[0],
            &goals.hpath.as_ref().expect("Goals chain")[0]
        ));
        // Every node below Q3 holds Q3's own chain, not a copy of it.
        let mut governed = 0;
        let mut stack: Vec<&Node> = q3.children.iter().collect();
        while let Some(node) = stack.pop() {
            assert!(Arc::ptr_eq(node.hpath.as_ref().expect("governed"), chain));
            governed += 1;
            stack.extend(&node.children);
        }
        assert!(governed >= 3, "the fixture has leaves under Q3: {governed}");
    }

    #[test]
    fn ref_anchor_guard_refuses_underscore_ids() {
        // The refusal carries the offending lexeme for the wire `bad_request`.
        assert_eq!(Ref::anchor("r-000042"), Ok(Ref::Anchor("r-000042".into())));
        assert_eq!(Ref::anchor("clean-1"), Ok(Ref::Anchor("clean-1".into())));
        assert_eq!(
            Ref::anchor("under-probe_x"),
            Err(BadAnchorId {
                id: "under-probe_x".into()
            })
        );
        assert_eq!(Ref::anchor("a_04"), Err(BadAnchorId { id: "a_04".into() }));
        assert_eq!(Ref::anchor(""), Err(BadAnchorId { id: String::new() }));
    }

    fn seg(h: &str) -> HpathSeg {
        HpathSeg {
            h: h.to_string(),
            n: None,
        }
    }

    fn seg_n(h: &str, n: u32) -> HpathSeg {
        HpathSeg {
            h: h.to_string(),
            n: Some(n),
        }
    }

    #[test]
    fn resolve_hpath_descends_containment_byte_exact() {
        let doc = build_plan();
        let goals = resolve(&doc, &Ref::Hpath(vec![seg("Goals")])).expect("Goals");
        assert_eq!(goals.span, 20..136);
        assert_eq!(goals.node_rev.0, "a6665baff294bd04");
        let q3 = resolve(&doc, &Ref::Hpath(vec![seg("Goals"), seg("Q3")])).expect("Q3");
        assert_eq!(q3.span, 49..72);
        assert_eq!(q3.node_rev.0, "33d5b0e1b27cb48b");
        // byte-exact: the mint plane never case-folds.
        assert_eq!(
            resolve(&doc, &Ref::Hpath(vec![seg("goals")])),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            resolve(&doc, &Ref::Hpath(vec![seg("Goals"), seg("Q9")])),
            Err(ResolveError::NotFound)
        );
        let file = resolve(&doc, &Ref::Hpath(vec![])).expect("empty hpath is the document");
        assert_eq!(file.span, 0..doc.raw.len(), "document span is the file");
        assert_eq!(file.node_rev, doc.root.node_rev);
    }

    #[test]
    fn resolve_fm_key_targets_the_key_line() {
        let doc = build_plan();
        let title = resolve(&doc, &Ref::FmKey("title".to_string())).expect("title fm_key");
        // Frozen §4.4: the fm_key leaf span is terminator-excluded — `[4,15]`,
        // not the fence-to-fence container `[0,20]` (§18 row 3).
        assert_eq!(title.span, 4..15);
        assert_eq!(&doc.raw[title.span.clone()], "title: Plan");
        let independent =
            blake3::hash(&doc.raw.as_bytes()[4..15]).to_hex().as_str()[..16].to_string();
        assert_eq!(title.node_rev.0, independent);
        // the frozen §4.4 `node_rev_before`.
        assert_eq!(independent, "fa77480c79a853bc");
        assert_eq!(
            resolve(&doc, &Ref::FmKey("nope".to_string())),
            Err(ResolveError::NotFound)
        );
    }

    /// GATE 2 (frozen §4.4 dry example): the armed-write transition
    /// `title: Plan` → `title: Plan v2` through resolve → `validate_batch` →
    /// apply lands `span_after` `[4,18]` and `node_rev_after`
    /// `fb49e9df2257fab8`, both terminator-excluded.
    #[test]
    fn fm_key_armed_write_lands_frozen_span_after_and_rev() {
        let doc = build_plan(); // S0
        let before = resolve(&doc, &Ref::FmKey("title".to_string())).expect("title S0");
        assert_eq!(before.span, 4..15);
        assert_eq!(before.node_rev.0, "fa77480c79a853bc");
        let b = batch(vec![match_edit(
            Ref::FmKey("title".to_string()),
            "Plan",
            "Plan v2",
            None,
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("fm_key armed write must validate");
        };
        let s1_raw = apply_validated(&doc.raw, &vb);
        let s1 = build(s1_raw.clone(), syntax::parse(&s1_raw));
        let after = resolve(&s1, &Ref::FmKey("title".to_string())).expect("title S1");
        assert_eq!(after.span, 4..18);
        assert_eq!(&s1.raw[after.span.clone()], "title: Plan v2");
        let independent =
            blake3::hash(&s1.raw.as_bytes()[4..18]).to_hex().as_str()[..16].to_string();
        assert_eq!(after.node_rev.0, independent);
        assert_eq!(independent, "fb49e9df2257fab8"); // frozen §4.4 node_rev_after
    }

    // U2.11 — frontmatter multi-line block-sequence write grain

    /// Pre-corruption specimen — well-formed `inputs:` block sequence.
    const SPECIMEN_FM_CLEAN: &str = "---\ntype: review\nsession: 22-01-meridian-attestation-module\nowner: \"[[a475ccfc]]\"\nrole: adversary (team-3, workflow-first arm)\nstatus: final\ncreated_at: 2026-07-22T23:45-04:00\ntags: [type/review, round2, cross-review, adversary]\ninputs:\n  - \"results/round2/design-1.md@d8536666b42dc8fd\"\n  - \"results/round2/design-2.md@a895cd0c580edf7b\"\n  - \"results/round2/design-3.md@32ed1508fb3396fa\"\n  - \"decisions/2026-07-22-meridian-go-end-state.md\"\n  - \"decisions/2026-07-22-pin-vocabulary-and-gating.md\"\n  - \"results/design-law-brief.md\"\n  - \"results/round-1-report.md\"\n  - \"results/engine-analysis.md\"\n  - \"[[substrate]]\"\n  - \"[[reconciliation]]\"\n  - \"[[attestation-tournament]]\"\nfinalized_at: 2026-07-23T00:20-04:00\n---\n\n# Cross-review — a475ccfc (team-3 adversary)\n\nbody\n";

    /// Corruption specimen — `finalized_at:` wedged under `inputs:`.
    const SPECIMEN_FM_WEDGED: &str = "---\ntype: review\nsession: 22-01-meridian-attestation-module\nowner: \"[[a475ccfc]]\"\nrole: adversary (team-3, workflow-first arm)\nstatus: final\ncreated_at: 2026-07-22T23:45-04:00\ntags: [type/review, round2, cross-review, adversary]\ninputs:\nfinalized_at: 2026-07-23T00:20-04:00\n  - \"results/round2/design-1.md@d8536666b42dc8fd\"\n  - \"results/round2/design-2.md@a895cd0c580edf7b\"\n  - \"results/round2/design-3.md@32ed1508fb3396fa\"\n  - \"decisions/2026-07-22-meridian-go-end-state.md\"\n  - \"decisions/2026-07-22-pin-vocabulary-and-gating.md\"\n  - \"results/design-law-brief.md\"\n  - \"results/round-1-report.md\"\n  - \"results/engine-analysis.md\"\n  - \"[[substrate]]\"\n  - \"[[reconciliation]]\"\n  - \"[[attestation-tournament]]\"\n---\n\n# Cross-review — a475ccfc (team-3 adversary)\n\nbody\n";

    fn specimen_clean() -> Document {
        build(
            SPECIMEN_FM_CLEAN.to_string(),
            syntax::parse(SPECIMEN_FM_CLEAN),
        )
    }

    /// U2.11: block-sequence `fm_key` grain spans full value (key + indented
    /// items); flow/scalar keep one-line grain (§1 leaf). Line-only grain orphaned blocks.
    #[test]
    fn fm_key_multiline_block_sequence_grain_spans_full_value() {
        let doc = specimen_clean();
        // block sequence → grain covers the key line and all 11 indented items.
        let inputs = resolve(&doc, &Ref::FmKey("inputs".to_string())).expect("inputs fm_key");
        let grain = &doc.raw[inputs.span.clone()];
        assert!(grain.starts_with("inputs:\n  - \"results/round2/design-1.md"));
        assert!(grain.ends_with("  - \"[[attestation-tournament]]\""));
        assert!(
            !grain.contains("finalized_at"),
            "grain must stop before the next top-level key"
        );
        // the rev covers the full block value, not just the key line.
        let independent = blake3::hash(grain.as_bytes()).to_hex().as_str()[..16].to_string();
        assert_eq!(inputs.node_rev.0, independent);

        // `tags:` (flow sequence, single line) → grain is exactly the key line.
        let tags = resolve(&doc, &Ref::FmKey("tags".to_string())).expect("tags fm_key");
        assert_eq!(
            &doc.raw[tags.span.clone()],
            "tags: [type/review, round2, cross-review, adversary]"
        );
        // `status:` (scalar) → grain is exactly the key line.
        let status = resolve(&doc, &Ref::FmKey("status".to_string())).expect("status fm_key");
        assert_eq!(&doc.raw[status.span.clone()], "status: final");
    }

    /// U2.11: the upsert replaces the whole `inputs:` value — the 11 items are
    /// gone, every sibling key survives byte-identical, and the minted rev is
    /// the rev over the clean new value.
    #[test]
    fn fm_multiline_upsert_encodes_correctly_no_orphan() {
        let doc = specimen_clean();
        let b = batch(vec![put_edit(
            Ref::FmKey("inputs".to_string()),
            PutAt::Upsert,
            "[design-1, design-2]",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("multi-line upsert must validate (encode correctly)");
        };
        let out = apply_validated(&doc.raw, &vb);
        let new_doc = build(out.clone(), syntax::parse(&out));

        // `inputs` is now the intended scalar — no orphaned block items.
        let inputs = resolve(&new_doc, &Ref::FmKey("inputs".to_string())).expect("inputs after");
        assert_eq!(
            &new_doc.raw[inputs.span.clone()],
            "inputs: [design-1, design-2]"
        );
        for orphan in [
            "results/round2/design-1.md@d8536666b42dc8fd",
            "results/round2/design-3.md@32ed1508fb3396fa",
            "[[attestation-tournament]]",
        ] {
            assert!(
                !out.contains(orphan),
                "orphaned block item survived: {orphan}"
            );
        }
        // every sibling key survives byte-identical.
        for (k, v) in [
            ("type", "type: review"),
            (
                "tags",
                "tags: [type/review, round2, cross-review, adversary]",
            ),
            ("finalized_at", "finalized_at: 2026-07-23T00:20-04:00"),
        ] {
            let r = resolve(&new_doc, &Ref::FmKey(k.to_string())).expect(k);
            assert_eq!(&new_doc.raw[r.span.clone()], v, "sibling {k} corrupted");
        }
        let honest = blake3::hash(b"inputs: [design-1, design-2]")
            .to_hex()
            .as_str()[..16]
            .to_string();
        assert_eq!(inputs.node_rev.0, honest);
    }

    /// N `fm_key` upserts on a BLOCKLESS document land ONE synthesized block —
    /// every key a line, all resolvable after the reparse. The broken shape
    /// stacked N `---` blocks (each planned independently against the
    /// pre-batch bytes), so only the first key parsed and the rest fell
    /// through as body noise (create-door birth-stamp regression, 2026-08-18).
    #[test]
    fn fm_upserts_on_blockless_doc_compose_one_block() {
        let raw = "# zz-born-card\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        let b = batch(vec![
            put_edit(
                Ref::FmKey("created".to_string()),
                PutAt::Upsert,
                "2026-08-18T13:24:07-04:00",
            ),
            put_edit(
                Ref::FmKey("session".to_string()),
                PutAt::Upsert,
                "18-00-adhoc",
            ),
            put_edit(
                Ref::FmKey("spawned-by".to_string()),
                PutAt::Upsert,
                "\"[[64cb50a1]]\"",
            ),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("three upserts on a blockless doc must validate");
        };
        let out = apply_validated(&doc.raw, &vb);
        assert_eq!(
            out,
            "---\ncreated: 2026-08-18T13:24:07-04:00\nsession: 18-00-adhoc\n\
             spawned-by: \"[[64cb50a1]]\"\n---\n# zz-born-card\n"
        );
        let new_doc = build(out.clone(), syntax::parse(&out));
        for (k, v) in [
            ("created", "created: 2026-08-18T13:24:07-04:00"),
            ("session", "session: 18-00-adhoc"),
            ("spawned-by", "spawned-by: \"[[64cb50a1]]\""),
        ] {
            let r = resolve(&new_doc, &Ref::FmKey(k.to_string())).expect(k);
            assert_eq!(
                &new_doc.raw[r.span.clone()],
                v,
                "{k} must parse as frontmatter"
            );
        }

        // The lone upsert still carries the whole block (`Whole` arm).
        let b1 = batch(vec![put_edit(
            Ref::FmKey("created".to_string()),
            PutAt::Upsert,
            "2026-08-18",
        )]);
        let SpliceVerdict::Validated(vb1) = validate_batch(&doc, None, &b1, None) else {
            panic!("one upsert on a blockless doc must validate");
        };
        assert_eq!(
            apply_validated(&doc.raw, &vb1),
            "---\ncreated: 2026-08-18\n---\n# zz-born-card\n"
        );
    }

    /// U2.11 round-trip byte-stability: the grain the reader sees is exactly the
    /// grain the writer replaces (`at:all`), so a no-op patch is a no-op on disk.
    #[test]
    fn fm_multiline_block_roundtrip_byte_stable() {
        let doc = specimen_clean();
        let inputs = resolve(&doc, &Ref::FmKey("inputs".to_string())).expect("inputs fm_key");
        let read_back = doc.raw[inputs.span.clone()].to_string();
        assert!(
            read_back.contains("\n  - \"[[reconciliation]]\""),
            "read the block"
        );
        let b = batch(vec![put_edit(
            Ref::FmKey("inputs".to_string()),
            PutAt::All,
            &read_back,
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("round-trip write must validate");
        };
        let out = apply_validated(&doc.raw, &vb);
        assert_eq!(
            out, SPECIMEN_FM_CLEAN,
            "read -> patch -> write must be byte-stable"
        );
    }

    /// U2.11: wedged `finalized_at:` empties `inputs` grain; items hang off
    /// `finalized_at`. Corrected grain follows YAML block scope (nearest column-0 key).
    #[test]
    fn fm_wedged_specimen_at_pinned_rev_grain() {
        let doc = build(
            SPECIMEN_FM_WEDGED.to_string(),
            syntax::parse(SPECIMEN_FM_WEDGED),
        );
        // `inputs:` is immediately followed by a column-0 key → empty value grain.
        let inputs = resolve(&doc, &Ref::FmKey("inputs".to_string())).expect("inputs fm_key");
        assert_eq!(&doc.raw[inputs.span.clone()], "inputs:");
        // the block items now hang off `finalized_at:`.
        let fin = resolve(&doc, &Ref::FmKey("finalized_at".to_string())).expect("finalized_at");
        let grain = &doc.raw[fin.span.clone()];
        assert!(
            grain.starts_with(
                "finalized_at: 2026-07-23T00:20-04:00\n  - \"results/round2/design-1.md"
            )
        );
        assert!(grain.ends_with("  - \"[[attestation-tournament]]\""));
    }

    /// Full-terminator trim (`\n`⇒1, `\r\n`⇒2, none⇒0) — §1 leaf law mechanics.
    #[test]
    fn trim_terminator_excludes_full_terminator_derived_data() {
        let lf = b"title: Plan\n";
        assert_eq!(trim_terminator(lf, 0, lf.len()), 11); // \n ⇒ trim 1
        let crlf = b"title: Plan\r\n";
        assert_eq!(trim_terminator(crlf, 0, crlf.len()), 11); // \r\n ⇒ trim 2, no dangling \r
        let bare = b"title: Plan";
        assert_eq!(trim_terminator(bare, 0, bare.len()), 11); // terminator-less ⇒ trim 0
        assert_eq!(trim_terminator(b"\n", 0, 1), 0); // never underflows `start`
    }

    #[test]
    fn resolve_hpath_duplicate_siblings_ambiguous_unless_occurrence_given() {
        // Two identical `## Beta` siblings under `# A`: the mint plane refuses to
        // silently pick (contract §2.1) — Ambiguous unless an occurrence `n`
        // disambiguates (1-based, document order).
        let raw = "# A\n\n## Beta\n\nfirst\n\n## Beta\n\nsecond\n".to_string();
        let doc = build(raw.clone(), syntax::parse(&raw));
        let ResolveError::Ambiguous(cands) =
            resolve(&doc, &Ref::Hpath(vec![seg("A"), seg("Beta")]))
                .expect_err("duplicate is ambiguous")
        else {
            panic!("duplicate sibling hpath must resolve Ambiguous");
        };
        assert_eq!(cands.len(), 2);
        let first = resolve(&doc, &Ref::Hpath(vec![seg("A"), seg_n("Beta", 1)])).expect("Beta#1");
        let second = resolve(&doc, &Ref::Hpath(vec![seg("A"), seg_n("Beta", 2)])).expect("Beta#2");
        assert!(
            first.span.start < second.span.start,
            "n follows document order"
        );
        assert_eq!(cands[0].span, first.span);
        assert_eq!(cands[1].span, second.span);
        assert_eq!(
            resolve(&doc, &Ref::Hpath(vec![seg("A"), seg_n("Beta", 3)])),
            Err(ResolveError::NotFound),
            "occurrence past the last match misses"
        );
    }

    #[test]
    fn resolve_anchor_duplicate_is_ambiguous_single_is_target() {
        let raw = "para one ^dup1\n\npara two ^dup1\n\nlone ^solo\n".to_string();
        let doc = build(raw.clone(), syntax::parse(&raw));
        let ResolveError::Ambiguous(cands) =
            resolve(&doc, &Ref::anchor("dup1").unwrap()).expect_err("dup anchor is ambiguous")
        else {
            panic!("duplicate anchor must resolve Ambiguous");
        };
        assert_eq!(cands.len(), 2);
        assert!(
            cands[0].span.start < cands[1].span.start,
            "candidates in document order"
        );
        let solo = resolve(&doc, &Ref::anchor("solo").unwrap()).expect("solo anchor");
        assert_ne!(solo.node_rev.0, "");
        assert_eq!(
            resolve(&doc, &Ref::anchor("absent").unwrap()),
            Err(ResolveError::NotFound)
        );
    }

    /// On the §6.3 worked S1 receipts fixture, `resolve_anchor` serves the
    /// anchor's host block-leaf — the `^r-000042` list-item line, terminator
    /// excluded (`[26,286]`, rev `60bbee70d4a63a48`) — not the 9-byte
    /// `[277,286]` inline `^id` marker span (§1 / §2.1 / §4.1 / §6.3).
    #[test]
    fn resolve_anchor_serves_host_block_leaf_s1_receipts() {
        let raw = merkle_fixtures().receipts_v1;
        assert_eq!(raw.len(), 287, "S1 receipts fixture is 287 bytes (§0.3)");
        let doc = build(raw.clone(), syntax::parse(&raw));
        let t = resolve(&doc, &Ref::anchor("r-000042").unwrap()).expect("mint resolves ^r-000042");
        assert_eq!(
            t.span,
            26..286,
            "host block-leaf span, not the [277,286] marker"
        );
        assert_eq!(
            t.node_rev.0, "60bbee70d4a63a48",
            "§6.3 rev over the block-leaf bytes"
        );
        assert_ne!(t.span, 277..286, "marker-grain defect must not resurface");
        // independent rev check over exactly the block-leaf bytes.
        let independent =
            blake3::hash(&raw.as_bytes()[26..286]).to_hex().as_str()[..16].to_string();
        assert_eq!(
            t.node_rev.0, independent,
            "rev = blake3(block-leaf bytes)[:16]"
        );
    }

    // validate_batch — §4.4 batch grammar + §5 CAS/failure split

    /// S2 plan (`plan_v2`) — state for §5.2 worked failures.
    fn plan_s2() -> Document {
        let raw = merkle_fixtures().plan_v2;
        build(raw.clone(), syntax::parse(&raw))
    }

    /// S1 plan (`plan_v1`): "ship by September", before the E4 Q4 append.
    fn plan_s1() -> Document {
        let raw = merkle_fixtures().plan_v1;
        build(raw.clone(), syntax::parse(&raw))
    }

    fn hpath(segs: &[&str]) -> Ref {
        Ref::Hpath(segs.iter().map(|h| seg(h)).collect())
    }

    fn match_edit(target: Ref, old: &str, new: &str, guard: Option<&str>) -> Edit {
        Edit {
            target,
            edit: EditKind::Match {
                old: old.to_string(),
                new: new.to_string(),
            },
            if_node_rev: guard.map(|g| NodeRev(g.to_string())),
        }
    }

    fn put_edit(target: Ref, at: PutAt, text: &str) -> Edit {
        Edit {
            target,
            edit: EditKind::Put {
                at,
                text: text.to_string(),
            },
            if_node_rev: None,
        }
    }

    fn batch(edits: Vec<Edit>) -> SpliceRequest {
        SpliceRequest {
            if_root: None,
            edits,
            engine: None,
        }
    }

    /// Reconstruct the applied bytes from a sealed batch's public edits — the
    /// pass `fs` will make.
    fn apply_validated(raw: &str, vb: &ValidatedBatch) -> String {
        let mut edits = vb.edits.clone();
        edits.sort_by_key(|e| (e.span.start, e.span.end));
        let mut out = String::new();
        let mut cursor = 0;
        for e in &edits {
            out.push_str(&raw[cursor..e.span.start]);
            out.push_str(&e.text);
            cursor = e.span.end;
        }
        out.push_str(&raw[cursor..]);
        out
    }

    /// GATE 1a (§5.2 frame 88): the client holds S0's Q3 rev (33d5…) against
    /// S2 where Q3 is 41f6… → `cas_mismatch{expected,actual}`, refresh.
    #[test]
    fn gate1_cas_mismatch_expected_actual() {
        let doc = plan_s2();
        let q3_bytes = &doc.raw.as_bytes()[49..75];
        let actual = blake3::hash(q3_bytes).to_hex().as_str()[..16].to_string();
        assert_eq!(actual, "41f643f034e5681f", "S2 Q3 rev, oracle-pinned");
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "ship by September",
            "ship by October",
            Some("33d5b0e1b27cb48b"),
        )]);
        assert_eq!(
            validate_batch(&doc, None, &b, None),
            SpliceVerdict::CasMismatch {
                expected: NodeRev("33d5b0e1b27cb48b".to_string()),
                actual: NodeRev("41f643f034e5681f".to_string()),
            }
        );
    }

    /// GATE 1b (§5.2 frame 89): guard passes (41f6…), old-string absent →
    /// `no_match{matches:0}`.
    #[test]
    fn gate1_no_match_guard_passed() {
        let doc = plan_s2();
        assert_eq!(
            doc.raw[49..75].matches("ship by August").count(),
            0,
            "old-string absent at S2 (Q3 says September)"
        );
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "ship by August",
            "ship by October",
            Some("41f643f034e5681f"),
        )]);
        assert_eq!(
            validate_batch(&doc, None, &b, None),
            SpliceVerdict::NoMatch { matches: 0 }
        );
    }

    /// GATE 1c (§5.2 frame 91): `item` occurs twice in Q4@S2 (`- item one`,
    /// `- new item`) → `not_unique{matches:2}`.
    #[test]
    fn gate1_not_unique_matches_two() {
        let doc = plan_s2();
        assert_eq!(
            doc.raw[75..150].matches("item").count(),
            2,
            "'item' twice in Q4@S2"
        );
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q4"]),
            "item",
            "entry",
            None,
        )]);
        assert_eq!(
            validate_batch(&doc, None, &b, None),
            SpliceVerdict::NotUnique { matches: 2 }
        );
    }

    /// GATE 2 (compile-level): no request-side type carries a byte span — a
    /// `SpliceRequest`/`Edit` cannot name an offset (D-C1). This test compiling
    /// at all is the gate.
    #[test]
    fn gate2_no_span_field_request_side() {
        let e = match_edit(hpath(&["Goals", "Q3"]), "a", "b", None);
        // Destructure every field — a `span` field would force a compile error.
        let Edit {
            target: _,
            edit: _,
            if_node_rev: _,
        } = &e;
        let SpliceRequest {
            if_root: _,
            edits: _,
            engine: _,
        } = batch(vec![e]);
    }

    /// The engine-minted span edit is sealed like any other edit: it lands in
    /// the sealed batch, is checked for disjointness against the caller's edits,
    /// and is char-alignment guarded.
    #[test]
    fn an_engine_edit_rides_the_sealed_batch_and_obeys_every_batch_rung() {
        let raw = "# A\n\nbody\n";
        let doc = build(raw.to_string(), syntax::parse(raw));

        // Alone: an EOF insert seals as one validated edit at that span.
        let mut req = batch(Vec::new());
        req.engine = Some(EngineEdit {
            span: raw.len()..raw.len(),
            text: "```meridian-lock\nversion: 1\n```\n".to_string(),
        });
        let SpliceVerdict::Validated(sealed) = validate_batch(&doc, None, &req, None) else {
            panic!("the engine edit validates");
        };
        assert_eq!(sealed.edits.len(), 1);
        assert_eq!(sealed.edits[0].span, raw.len()..raw.len());

        // Beside a caller edit on a disjoint target: both seal, in offset order.
        let mut both = batch(vec![match_edit(hpath(&["A"]), "body", "BODY", None)]);
        both.engine = req.engine.clone();
        let SpliceVerdict::Validated(sealed) = validate_batch(&doc, None, &both, None) else {
            panic!("caller edit + engine edit validate together");
        };
        assert_eq!(sealed.edits.len(), 2);
        assert!(sealed.edits[0].span.start < sealed.edits[1].span.start);

        // Overlapping the caller's target span: the disjointness rung refuses.
        let mut clash = batch(vec![put_edit(hpath(&["A"]), PutAt::All, "# A\n")]);
        clash.engine = Some(EngineEdit {
            span: 2..4,
            text: "x".to_string(),
        });
        assert!(
            matches!(
                validate_batch(&doc, None, &clash, None),
                SpliceVerdict::Overlap { .. }
            ),
            "an engine edit is not exempt from disjointness"
        );

        // Out of range / mid-character: refused, never spliced into thin air.
        let mut bad = batch(Vec::new());
        bad.engine = Some(EngineEdit {
            span: raw.len()..raw.len() + 5,
            text: "x".to_string(),
        });
        assert_eq!(
            validate_batch(&doc, None, &bad, None),
            SpliceVerdict::MultibyteSplit,
            "a span past the end fails the char-alignment guarantor"
        );

        let uni = "# Ünïcode\n";
        let udoc = build(uni.to_string(), syntax::parse(uni));
        let mut split = batch(Vec::new());
        split.engine = Some(EngineEdit {
            span: 3..4, // inside the two-byte `Ü`
            text: "x".to_string(),
        });
        assert_eq!(
            validate_batch(&udoc, None, &split, None),
            SpliceVerdict::MultibyteSplit
        );
    }

    /// GATE 3 (seal, positive): a valid batch yields the capability token `fs`
    /// demands. The negative half is the `compile_fail` doctest on
    /// [`ValidatedBatch`].
    #[test]
    fn gate3_seal_minted_on_success() {
        let doc = plan_s1();
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "ship by September",
            "ship by October",
            Some("41f643f034e5681f"),
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("clean CAS + unique match must validate");
        };
        assert_eq!(vb.edits.len(), 1);
        assert!(vb.receipt.is_none());
    }

    /// The receipt append rides inside the sealed batch (§6.1) so it commits in
    /// the same batch.
    #[test]
    fn seal_carries_receipt_append() {
        let doc = plan_s1();
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "ship by September",
            "ship by October",
            None,
        )]);
        let receipt = ReceiptAppend {
            span: 26..26,
            text: "- splice notes/plan.md ^r-000099".to_string(),
        };
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, Some(receipt.clone()))
        else {
            panic!("must validate");
        };
        assert_eq!(vb.receipt, Some(receipt), "receipt rides inside the seal");
    }

    /// A clean E3 match applies as raw replacement: Q3 August→September on S0
    /// yields `plan_v1` byte-exact.
    #[test]
    fn validated_match_applies_to_s1() {
        let doc = build_plan(); // S0
        let b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "ship by August",
            "ship by September",
            Some("33d5b0e1b27cb48b"),
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("E3 must validate");
        };
        assert_eq!(
            apply_validated(&doc.raw, &vb),
            merkle_fixtures().plan_v1,
            "match replacement reproduces S1"
        );
    }

    /// GATE 5 (§4.4 at:end raw-concat): E4 appends `- new item\n` at Q4's
    /// span-end (EOF) → `plan_v2` by pure byte concatenation, no synthesized
    /// separator.
    #[test]
    fn gate5_at_end_raw_concat() {
        let doc = plan_s1();
        let f = merkle_fixtures();
        let b = batch(vec![put_edit(
            hpath(&["Goals", "Q4"]),
            PutAt::End,
            "- new item\n",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("at:end append must validate");
        };
        let applied = apply_validated(&doc.raw, &vb);
        assert_eq!(applied, f.plan_v2, "byte-exact S2");
        assert_eq!(
            applied,
            format!("{}{}", f.plan_v1, "- new item\n"),
            "pure raw concat — no synthesized separator"
        );
        assert_eq!(vb.edits[0].span, 139..139, "insert at Q4 span-end");
    }

    /// The rev-on-change guard (node-rev-merkle-spec §2), on the host kinds
    /// that carry a terminator-excluding LINE-grain leaf span. `at:"end"`
    /// puts its insertion point ON the terminator, so a `text` opening with
    /// a newline lands in a fresh line the node never covers: the file
    /// changes, the node does not, and the armed transition would be a lie.
    ///
    /// Since the F-R4 host widening, host kind discriminates by GRAIN:
    /// list-item and heading hosts stay line-grain and refuse; a paragraph
    /// host is the whole run, so the same `"\nX"` EXTENDS the paragraph —
    /// the node's bytes change, the rev moves, and the write is accepted
    /// with a true transition (see the paragraph case below).
    #[test]
    fn end_append_escaping_its_node_refuses_on_every_anchor_host() {
        for (name, raw, id) in [
            ("list item", "- item one ^li-1\n- item two\n", "li-1"),
            ("heading line", "# Top ^h-1\n\nbody text\n", "h-1"),
        ] {
            let doc = build(raw.to_string(), syntax::parse(raw));
            let b = batch(vec![put_edit(Ref::anchor(id).unwrap(), PutAt::End, "\nX")]);
            let SpliceVerdict::TransitionUnrepresentable { target } =
                validate_batch(&doc, None, &b, None)
            else {
                panic!("{name} host: an end-append that escapes its node must refuse");
            };
            assert_eq!(
                target,
                Ref::anchor(id).unwrap(),
                "{name}: names the offender"
            );
        }
    }

    /// The F-R4 counterpart: a paragraph host is run-grain, so the end-append
    /// that used to escape the marker's line now lands INSIDE the block — the
    /// appended line becomes paragraph continuation, the node's bytes change,
    /// and the guard sees a true rev transition instead of a constant.
    #[test]
    fn end_append_on_a_paragraph_host_extends_the_run() {
        let raw = "# Top\n\ncompletely different paragraph text here ^zzz-9\n\n## Alpha\n\nbody\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        let b = batch(vec![put_edit(
            Ref::anchor("zzz-9").unwrap(),
            PutAt::End,
            "\nX",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("a run-grain host accepts the append that extends it");
        };
        let applied = apply_validated(&doc.raw, &vb);
        let new_doc = build(applied.clone(), syntax::parse(&applied));
        let after = resolve(&new_doc, &Ref::anchor("zzz-9").unwrap())
            .expect("anchor still resolves post-append");
        assert_eq!(
            &new_doc.raw[after.span.clone()],
            "completely different paragraph text here ^zzz-9\nX",
            "the appended line joined the host run"
        );
    }

    /// EVERY scope that can reach the escape, measured at v1.0.0 and held here
    /// so no future narrowing can quietly drop one. `at:"end"`, `at:"all"`,
    /// `at:"content"` and `match` all place a byte past a leaf's span when
    /// their text ends in a separator — and `match` is NOT an `at:` scope, so
    /// a guard enumerating scopes would miss it by construction.
    #[test]
    fn every_scope_that_writes_past_a_leaf_span_refuses() {
        let raw = "- item one ^li-1\n- item two\n";
        let li = || Ref::anchor("li-1").unwrap();
        let cases: Vec<(&str, Edit)> = vec![
            ("at:end", put_edit(li(), PutAt::End, "\nX")),
            (
                "at:all + separator",
                put_edit(li(), PutAt::All, "- item one ^li-1\n"),
            ),
            (
                "at:content + separator",
                put_edit(li(), PutAt::Content, "- item one ^li-1\n"),
            ),
            (
                "match, new ends in a separator",
                Edit {
                    target: li(),
                    edit: EditKind::Match {
                        old: "^li-1".into(),
                        new: "^li-1\n".into(),
                    },
                    if_node_rev: None,
                },
            ),
        ];
        for (name, edit) in cases {
            let doc = build(raw.to_string(), syntax::parse(raw));
            let SpliceVerdict::TransitionUnrepresentable { target } =
                validate_batch(&doc, None, &batch(vec![edit]), None)
            else {
                panic!("{name}: a write past the named span must refuse");
            };
            assert_eq!(target, li(), "{name}: names the offender");
        }
    }

    /// The same escape on an `fm_key` leaf, whose span excludes its terminator
    /// by the §4.4 leaf law — the family is defined over the SPAN LAW, not over
    /// the anchor door.
    #[test]
    fn fm_key_leaf_writes_past_its_span_refuse() {
        let raw = "---\ntitle: Plan\n---\n\n# Top\n\nbody\n";
        let key = || Ref::FmKey("title".into());
        for (name, edit) in [
            ("at:end", put_edit(key(), PutAt::End, "\nowner: zt")),
            (
                "at:all + separator",
                put_edit(key(), PutAt::All, "title: Plan\n"),
            ),
        ] {
            let doc = build(raw.to_string(), syntax::parse(raw));
            let SpliceVerdict::TransitionUnrepresentable { target } =
                validate_batch(&doc, None, &batch(vec![edit]), None)
            else {
                panic!("fm_key {name}: a write past the named span must refuse");
            };
            assert_eq!(target, key());
        }
    }

    /// The NO-fire half, and it is what keeps the guard from being a blanket
    /// ban: a write whose bytes land INSIDE its target commits. Without these
    /// the refusals above would pass just as well on an engine that refused
    /// everything.
    #[test]
    fn writes_that_land_inside_their_node_still_validate() {
        // A section span is newline-inclusive and runs to the next heading, so
        // every scope's bytes land inside it — including a trailing separator.
        let doc = plan_s1();
        let b = batch(vec![put_edit(
            hpath(&["Goals", "Q4"]),
            PutAt::End,
            "- new item\n",
        )]);
        assert!(
            matches!(
                validate_batch(&doc, None, &b, None),
                SpliceVerdict::Validated(_)
            ),
            "at:end on a section writes inside its own span"
        );

        // The same scopes on the leaf, WITHOUT a trailing separator: the bytes
        // are contained, so they commit. This is the line the guard walks.
        let raw = "- item one ^li-1\n- item two\n";
        let li = || Ref::anchor("li-1").unwrap();
        for (name, edit) in [
            ("at:all", put_edit(li(), PutAt::All, "- item ONE ^li-1")),
            (
                "match",
                Edit {
                    target: li(),
                    edit: EditKind::Match {
                        old: "one".into(),
                        new: "ONE".into(),
                    },
                    if_node_rev: None,
                },
            ),
        ] {
            let doc = build(raw.to_string(), syntax::parse(raw));
            assert!(
                matches!(
                    validate_batch(&doc, None, &batch(vec![edit]), None),
                    SpliceVerdict::Validated(_)
                ),
                "{name} without a trailing separator lands inside the node"
            );
        }
    }

    /// GATE 4a (§4.4 disjointness, region grain): two edits whose replaced
    /// regions overlap refuse `overlap` (`bad_request`), carrying the
    /// offending batch indices + regions.
    #[test]
    fn gate4_overlap_bad_request() {
        let doc = plan_s2();
        let b = batch(vec![
            put_edit(hpath(&["Goals"]), PutAt::All, "# Goals\n\nrewritten\n"),
            match_edit(hpath(&["Goals", "Q3"]), "September", "October", None),
        ]);
        let SpliceVerdict::Overlap { edits, spans } = validate_batch(&doc, None, &b, None) else {
            panic!("a whole-tree rewrite plus an edit inside it must refuse overlap");
        };
        assert_eq!(edits, vec![0, 1], "the offending pair, batch order");
        assert_eq!(
            spans,
            vec![20..150, 64..73],
            "Goals rewrite ⊃ Q3 match bytes"
        );
    }

    /// The region-grain mirror of gate 4a: NESTED TARGETS whose replaced
    /// regions touch different bytes compose in one batch (§4.4 amended
    /// 2026-08-06) — an append at the parent's span-end plus a `match` inside
    /// a child is the mixed-batch shape the target-grain law wrongly refused.
    #[test]
    fn gate4_nested_targets_disjoint_regions_validate() {
        let doc = plan_s2();
        let b = batch(vec![
            put_edit(hpath(&["Goals"]), PutAt::End, "x\n"),
            match_edit(hpath(&["Goals", "Q3"]), "September", "October", None),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("nested targets with disjoint regions must validate");
        };
        let applied = apply_validated(&doc.raw, &vb);
        assert_eq!(
            applied,
            format!("{}x\n", doc.raw.replace("September", "October")),
            "match landed in Q3, append landed at Goals span-end"
        );
    }

    /// Regression (run-plane `set_field` of an existing key then a NEW key):
    /// the first-key replace region `4..16` and the new key's
    /// zero-width insert `4..4` share a start byte. `first_overlap` reads them
    /// disjoint under (start, end) order; the apply pass must use the SAME
    /// order, or the replace applies first and the cursor runs past the insert
    /// (`raw[16..4]` — exit 101, no receipt). Both fields land, in one batch,
    /// whichever order the caller names them.
    #[test]
    fn gate4_replace_first_key_plus_insert_at_its_start_lands_both() {
        let raw = "---\nstatus: todo\n---\n# c3\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        for (edits, name) in [
            (
                vec![
                    put_edit(Ref::FmKey("status".to_string()), PutAt::Upsert, "one"),
                    put_edit(Ref::FmKey("nope".to_string()), PutAt::Upsert, "two"),
                ],
                "existing then new",
            ),
            (
                vec![
                    put_edit(Ref::FmKey("nope".to_string()), PutAt::Upsert, "two"),
                    put_edit(Ref::FmKey("status".to_string()), PutAt::Upsert, "one"),
                ],
                "new then existing",
            ),
        ] {
            let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &batch(edits), None)
            else {
                panic!("{name}: a first-key replace plus a boundary insert must validate");
            };
            assert_eq!(
                vb.edits.iter().map(|e| e.span.clone()).collect::<Vec<_>>(),
                vec![4..4, 4..16],
                "{name}: the sealed order puts the insert before the region it touches"
            );
            assert_eq!(
                apply_validated(&doc.raw, &vb),
                "---\nnope: two\nstatus: one\n---\n# c3\n",
                "{name}"
            );
        }
    }

    /// Regression (reviewer `36637e1a` on PR 214, finding 1): the SAME
    /// frontmatter key upserted twice in one batch. The two arms used to
    /// disagree on whether the key existed before the write — an EXISTING key
    /// planned two identical non-empty replace regions and refused `overlap`,
    /// an ABSENT key planned two zero-width inserts at the block's first-key
    /// offset (`4..4`, `4..4`), which satisfy `a.end <= b.start` and read
    /// disjoint, so the key landed TWICE. One law now: both arms refuse
    /// `overlap` with the offending pair in batch order.
    #[test]
    fn gate4_same_fm_key_twice_refuses_whether_or_not_the_key_exists() {
        let raw = "---\ntitle: c\n---\n# c\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        for (key, name, want) in [
            (
                "title",
                "existing key — two identical replace regions",
                4..12,
            ),
            (
                "nope",
                "absent key — two zero-width inserts at one point",
                4..4,
            ),
        ] {
            let b = batch(vec![
                put_edit(Ref::FmKey(key.to_string()), PutAt::Upsert, "one"),
                put_edit(Ref::FmKey(key.to_string()), PutAt::Upsert, "two"),
            ]);
            let SpliceVerdict::Overlap { edits, spans } = validate_batch(&doc, None, &b, None)
            else {
                panic!("{name}: two upserts of one key must refuse overlap");
            };
            assert_eq!(edits, vec![0, 1], "{name}: the offending pair, batch order");
            assert_eq!(
                spans,
                vec![want.clone(), want],
                "{name}: both edits' planned regions"
            );
        }
    }

    /// The sibling of the law above: DIFFERENT keys sharing one insertion
    /// point still compose. Two absent keys both plan `4..4`, and refusing
    /// them would break every multi-key birth the armed doors write.
    #[test]
    fn gate4_two_distinct_absent_fm_keys_at_one_point_still_land() {
        let raw = "---\ntitle: c\n---\n# c\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        let b = batch(vec![
            put_edit(Ref::FmKey("alpha".to_string()), PutAt::Upsert, "one"),
            put_edit(Ref::FmKey("beta".to_string()), PutAt::Upsert, "two"),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("two distinct absent keys at one insertion point must validate");
        };
        assert_eq!(
            apply_validated(&doc.raw, &vb),
            "---\nalpha: one\nbeta: two\ntitle: c\n---\n# c\n",
            "both keys land, request order preserved at the shared point"
        );
    }

    /// The F2 mixed-batch shape at model grain: append to a section plus a
    /// sibling-section birth lowered as `put at:"end"` on the PARENT (the
    /// engine's `create` lowering) — one batch, both zero-width inserts land.
    #[test]
    fn gate4_append_plus_sibling_birth_one_batch() {
        let doc = plan_s2();
        let b = batch(vec![
            put_edit(hpath(&["Goals", "Q3"]), PutAt::End, "- probe\n"),
            put_edit(hpath(&["Goals"]), PutAt::End, "\n## Q5\n\nborn\n"),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("append + sibling birth must validate as one batch");
        };
        let applied = apply_validated(&doc.raw, &vb);
        let mut expected = doc.raw.as_str().to_owned();
        expected.insert_str(75, "- probe\n"); // Q3 span-end
        expected.push_str("\n## Q5\n\nborn\n"); // Goals span-end (EOF)
        assert_eq!(applied, expected);

        // Order-independence: the reversed batch validates identically.
        let rev = batch(vec![
            put_edit(hpath(&["Goals"]), PutAt::End, "\n## Q5\n\nborn\n"),
            put_edit(hpath(&["Goals", "Q3"]), PutAt::End, "- probe\n"),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &rev, None) else {
            panic!("the reversed mixed batch must validate too");
        };
        assert_eq!(apply_validated(&doc.raw, &vb), expected);
    }

    /// Two zero-width inserts at ONE byte (append to the last child + birth
    /// under the parent, both at EOF) are disjoint and apply in request order.
    #[test]
    fn gate4_same_point_inserts_apply_in_request_order() {
        let doc = plan_s2();
        let b = batch(vec![
            put_edit(hpath(&["Goals", "Q4"]), PutAt::End, "- tail\n"),
            put_edit(hpath(&["Goals"]), PutAt::End, "\n## Q5\n\nborn\n"),
        ]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("same-point inserts must validate");
        };
        assert_eq!(
            apply_validated(&doc.raw, &vb),
            format!("{}- tail\n\n## Q5\n\nborn\n", doc.raw),
            "request order at the shared byte: Q4's tail before Q5's birth"
        );
    }

    /// The candidate a sealed batch mints is the document validation parsed,
    /// and it equals an independent splice-then-parse of the sealed edits:
    /// same bytes, same tree, same revs, own path stamped. The batch carries
    /// every ordering case the two splices could disagree on — an insert at a
    /// replaced region's start byte, two inserts at one byte, an engine edit.
    #[test]
    fn candidate_of_batch_is_the_validated_reparse() {
        let raw = "---\nstatus: todo\n---\n# c3\n\n## A\n\nbody\n\n## B\n\ntail\n";
        let doc = build(raw.to_string(), syntax::parse(raw));
        let body = raw.find("body").expect("fixture has the engine target");
        let mut b = batch(vec![
            put_edit(Ref::FmKey("status".to_string()), PutAt::Upsert, "one"),
            put_edit(Ref::FmKey("nope".to_string()), PutAt::Upsert, "two"),
            put_edit(hpath(&["c3", "B"]), PutAt::End, "- last\n"),
            put_edit(hpath(&["c3"]), PutAt::End, "\n## C\n\nborn\n"),
        ]);
        b.engine = Some(EngineEdit {
            span: body..body + 4,
            text: "BODY".to_string(),
        });
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("the mixed batch must validate");
        };

        let spliced = apply_validated(&doc.raw, &vb);
        assert_eq!(
            spliced,
            "---\nnope: two\nstatus: one\n---\n# c3\n\n## A\n\nBODY\n\n## B\n\ntail\n- last\n\n## C\n\nborn\n",
            "the fixture exercises all three orderings"
        );
        let want = candidate_of_body("notes/c3.md", spliced.clone());
        let got = candidate_of_batch("notes/c3.md", &vb);
        assert_eq!(got.raw(), spliced, "bytes");
        assert_eq!(
            format!("{:?}", got.document().root),
            format!("{:?}", want.document().root),
            "tree, spans, revs and the stamped path"
        );

        // A second mint under another path reads the same sealed document:
        // stamping the first candidate did not write through to the batch.
        let other = candidate_of_batch("notes/other.md", &vb);
        assert!(
            matches!(&other.document().root.kind, NodeKind::Document { path, .. } if path == "notes/other.md")
        );
        assert_eq!(other.raw(), spliced);
    }

    /// GATE 4b (§4.4 `would_corrupt`): a separator-less `at:"end"` on a non-final
    /// section bleeds into the next heading and destroys it — the reparse loses
    /// containment → `would_corrupt{lost}`.
    #[test]
    fn gate4_would_corrupt_lost() {
        let doc = plan_s2();
        // `MORE` (no leading \n) inserted at Q3's span-end (= Q4's heading start)
        // yields `…September\n\nMORE## Q4…` — `## Q4` is no longer at line start.
        let b = batch(vec![put_edit(hpath(&["Goals", "Q3"]), PutAt::End, "MORE")]);
        let SpliceVerdict::WouldCorrupt { lost, cause } = validate_batch(&doc, None, &b, None)
        else {
            panic!("heading-destroying append must refuse would_corrupt");
        };
        assert_eq!(
            lost,
            vec![vec!["Goals".to_string(), "Q4".to_string()]],
            "Q4 (disjoint from the edit) was destroyed"
        );
        assert_eq!(
            cause,
            Some(CorruptCause::HeadingDestroyed),
            "`## Q4` stopped parsing as a heading — the newline law's own cause"
        );
    }

    /// GATE 4c (§4.4 `would_corrupt{containment_lost}`, cause `reparented`): a
    /// SHALLOWER heading written into a section's content adopts the sections
    /// that follow it. Their headings still parse — the hpaths do not resolve —
    /// so the measured cause must NOT be the newline-glue one, whose remedy
    /// (carry your own `\n`) cannot repair this batch.
    #[test]
    fn gate4_would_corrupt_reparented() {
        let doc = plan_s2();
        let b = batch(vec![put_edit(
            hpath(&["Goals", "Q3"]),
            PutAt::Content,
            "pre\n\n# Zombie\n\npost\n",
        )]);
        let SpliceVerdict::WouldCorrupt { lost, cause } = validate_batch(&doc, None, &b, None)
        else {
            panic!("a level-1 heading injected into a level-2 body reparents Q4");
        };
        assert_eq!(
            lost,
            vec![vec!["Goals".to_string(), "Q4".to_string()]],
            "Q4 now hangs under Zombie, so Goals/Q4 no longer resolves"
        );
        assert_eq!(
            cause,
            Some(CorruptCause::Reparented),
            "`## Q4` still parses at level 2 — its ancestry moved, nothing was destroyed"
        );
    }

    /// A well-formed `at:"end"` on the same non-final section (leading `\n`
    /// carried by the caller) preserves containment → validates. The mirror of
    /// gate 4b.
    #[test]
    fn at_end_with_separator_preserves_containment() {
        let doc = plan_s2();
        let b = batch(vec![put_edit(
            hpath(&["Goals", "Q3"]),
            PutAt::End,
            "extra\n",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("separator-carrying append must validate");
        };
        let applied = apply_validated(&doc.raw, &vb);
        assert!(
            applied.contains("\n\nextra\n## Q4\n"),
            "Q4 heading survives"
        );
    }

    /// U2.2 refuse-ambiguous-only: a file with a duplicate heading refuses only
    /// the write that addresses the ambiguous selector — an unambiguous sibling
    /// still validates, and the duplicate is addressable by node index.
    #[test]
    fn duplicate_heading_refuses_ambiguous_only_sibling_serves() {
        // two `## Objective` under `# Task`, plus an unambiguous `## Notes`.
        let raw = "# Task\n\n## Objective\n\nalpha ^a1b2c3\n\n## Objective\n\nbeta ^d4e5f6\n\n## Notes\n\ngamma\n".to_string();
        let doc = build(raw.clone(), syntax::parse(&raw));

        // (a) a write at the ambiguous bare selector refuses, naming both targets.
        let amb = batch(vec![put_edit(
            hpath(&["Task", "Objective"]),
            PutAt::Content,
            "rewritten\n",
        )]);
        let SpliceVerdict::Ambiguous(cands) = validate_batch(&doc, None, &amb, None) else {
            panic!("a write at the ambiguous selector must refuse Ambiguous");
        };
        assert_eq!(cands.len(), 2, "both duplicates are named candidates");

        // (b) a write at the unambiguous sibling still serves — a stray
        // duplicate elsewhere does not poison a byte-disjoint write.
        let sibling = batch(vec![put_edit(
            hpath(&["Task", "Notes"]),
            PutAt::Content,
            "served\n",
        )]);
        assert!(
            matches!(
                validate_batch(&doc, None, &sibling, None),
                SpliceVerdict::Validated(_)
            ),
            "an unambiguous sibling write must validate despite the file's duplicate heading"
        );

        // (c) the duplicate is addressable by node index (`n=`).
        let by_index = batch(vec![put_edit(
            Ref::Hpath(vec![seg("Task"), seg_n("Objective", 1)]),
            PutAt::Content,
            "first only\n",
        )]);
        assert!(
            matches!(
                validate_batch(&doc, None, &by_index, None),
                SpliceVerdict::Validated(_)
            ),
            "node-index addressing disambiguates the duplicate"
        );
    }

    /// `put{at:"content"}` replaces the content span, heading PRESERVED (§4.4);
    /// `put{at:"all"}` replaces the full span, heading included. The content
    /// span begins after the heading line's terminator.
    #[test]
    fn put_content_preserves_heading_all_replaces_it() {
        let doc = plan_s2();
        let content = batch(vec![put_edit(
            hpath(&["Goals", "Q3"]),
            PutAt::Content,
            "REPLACED\n",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &content, None) else {
            panic!("put:content must validate");
        };
        assert_eq!(vb.edits[0].span, 55..75, "content span: after `## Q3\\n`");
        assert!(apply_validated(&doc.raw, &vb).contains("## Q3\nREPLACED\n## Q4"));

        let all = batch(vec![put_edit(
            hpath(&["Goals", "Q3"]),
            PutAt::All,
            "## Q3\ndone\n",
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &all, None) else {
            panic!("put:all must validate");
        };
        assert_eq!(vb.edits[0].span, 49..75, "full span, heading included");
    }

    /// `if_root` is the world guard, checked FIRST (§5.1): a mismatch fails the
    /// whole batch (`root_mismatch` → resync); an equal guard proceeds.
    #[test]
    fn if_root_world_guard_checked_first() {
        let doc = plan_s2();
        let live = MerkleRoot("b3:aaaa".to_string());
        let mut b = batch(vec![match_edit(
            hpath(&["Goals", "Q3"]),
            "September",
            "October",
            None,
        )]);
        b.if_root = Some(MerkleRoot("b3:bbbb".to_string()));
        assert_eq!(
            validate_batch(&doc, Some(&live), &b, None),
            SpliceVerdict::RootMismatch {
                expected: MerkleRoot("b3:bbbb".to_string()),
                actual: live.clone(),
            }
        );
        b.if_root = Some(live.clone());
        assert!(matches!(
            validate_batch(&doc, Some(&live), &b, None),
            SpliceVerdict::Validated(_)
        ));
    }

    /// A missing target → `ref_not_found` (refresh, §4.5).
    #[test]
    fn missing_target_ref_not_found() {
        let doc = plan_s2();
        let b = batch(vec![match_edit(hpath(&["Goals", "Q9"]), "a", "b", None)]);
        assert_eq!(
            validate_batch(&doc, None, &b, None),
            SpliceVerdict::RefNotFound
        );
    }

    /// GATE 6 (§1 write-side multibyte refusal): a replaced region off a UTF-8
    /// char boundary refuses `bad_request`. White-box, because the state is
    /// unrepresentable through the public `match`/`put` API.
    #[test]
    fn gate6_multibyte_split_guarantor() {
        // `日` = E6 97 A5 (bytes 0..3); byte 1 and 2 are mid-character.
        assert_eq!(
            guard_char_aligned("日本", &(1..3)),
            Err(SpliceVerdict::MultibyteSplit),
            "region starting mid-`日` refuses"
        );
        assert_eq!(
            guard_char_aligned("日本", &(0..3)),
            Ok(()),
            "aligned region (whole `日`) passes"
        );
        assert_eq!(guard_char_aligned("café", &(3..5)), Ok(()), "`é` is [3,5)");
    }

    /// GATE 6 black-box: a `match` over multibyte content validates and applies
    /// cleanly.
    #[test]
    fn gate6_multibyte_match_validates() {
        let raw = "# Café ☕\n\ncafé ☕ 日本語 tea\n".to_string();
        let doc = build(raw.clone(), syntax::parse(&raw));
        let b = batch(vec![match_edit(
            hpath(&["Café ☕"]),
            "日本語",
            "コーヒー",
            None,
        )]);
        let SpliceVerdict::Validated(vb) = validate_batch(&doc, None, &b, None) else {
            panic!("legitimate multibyte match must validate");
        };
        assert_eq!(
            apply_validated(&doc.raw, &vb),
            "# Café ☕\n\ncafé ☕ コーヒー tea\n"
        );
    }

    // merkle_root — §12.2 encoding + §12.3 prefix bump

    // Frozen hex ground truth (independently recomputed).
    const R0_HEX: &str = "74162a12ff0b323b52be37359cf5144fcc254ecf8801958402514a763829b5e9";
    const R1_HEX: &str = "7f3b44376c719be236279e168c22fa2f4d346cd6e5da5bcf0784adb72e7c1f12";
    const R2_HEX: &str = "6e866e13b5e65ef9961c050f8a621cf1980b00ee293be650deef5f4dbc6823f0";
    const R0_WRONG_HEX: &str = "75a61c883e372102cfe7d75e94992b9be65e33fbe95956897a4cf2ea45bb8f1b";
    const R_V0_DRAFTS_HEX: &str =
        "f8b4c62ce36f5873eb46db5cdf41db2436a3cba67ec5c47bebadbeaa8fe71ea3";

    // Non-plan fixture bytes, verbatim from the contract §0.3 fixture bytes (docs/wire-contract.md).
    const RECEIPTS_V0: &str = "# Receipts \u{2014} 2026-07-18\n"; // em dash = 3-byte UTF-8
    const GH_README: &str = "# CI notes\n";
    const DRAFT_TMP: &str = "scratch\n";

    /// The six-root corpus fixtures: raw plan/receipts bytes across S0→S2, each
    /// receipts file interpolating the prior root token + the Q3/Q4 section
    /// revs. Byte-length asserts guard the transcription.
    struct MerkleFixtures {
        plan_v0: String,
        plan_v1: String,
        plan_v2: String,
        receipts_v0: String,
        receipts_v1: String,
        receipts_v2: String,
    }

    fn merkle_fixtures() -> MerkleFixtures {
        let plan_v0 = PLAN_S0.to_string();
        let plan_v1 = plan_v0.replace("ship by August", "ship by September");
        let plan_v2 = format!("{plan_v1}- new item\n");

        let receipts_v0 = RECEIPTS_V0.to_string();
        // Receipt lines exactly as §6.3 prints them (fingerprint_before + §2.1
        // JSON target form, rebaselined 2026-08-09).
        let receipt_42 = format!(
            "- splice notes/plan.md id=42 actor=agent:b0864fb2 now=2026-07-18T20:31:04Z \
             fingerprint_before=b3:{R0_HEX} edits=1 target.hpath=[{{\"h\":\"Goals\"}},{{\"h\":\"Q3\"}}] match 33d5b0e1b27cb48b->41f643f034e5681f ^r-000042\n"
        );
        let receipts_v1 = format!("{receipts_v0}{receipt_42}");
        let receipt_43 = format!(
            "- splice notes/plan.md id=57 actor=agent:b0864fb2 now=2026-07-18T20:33:41Z \
             fingerprint_before=b3:{R1_HEX} edits=1 target.hpath=[{{\"h\":\"Goals\"}},{{\"h\":\"Q4\"}}] put:end 4b8bc385a58da0e0->f43203a1f0b4c9a3 ^r-000043\n"
        );
        let receipts_v2 = format!("{receipts_v1}{receipt_43}");

        // Transcription guards (contract §0.3 sizes + §6.3 receipt-line bytes).
        assert_eq!(plan_v0.len(), 136);
        assert_eq!(plan_v1.len(), 139);
        assert_eq!(plan_v2.len(), 150);
        assert_eq!(receipts_v0.len(), 26);
        assert_eq!(receipt_42.len(), 261);
        assert_eq!(receipt_43.len(), 263);
        assert_eq!(receipts_v1.len(), 287);
        assert_eq!(receipts_v2.len(), 550);

        MerkleFixtures {
            plan_v0,
            plan_v1,
            plan_v2,
            receipts_v0,
            receipts_v1,
            receipts_v2,
        }
    }

    /// Gate root 1–3: R0/R1/R2, the corpus root at S0/S1/S2 (version 0 ⇒ `b3:`).
    #[test]
    fn merkle_root_r0_r1_r2() {
        let f = merkle_fixtures();
        let r0 = merkle_root(
            &[
                ("notes/plan.md", f.plan_v0.as_bytes()),
                ("receipts/2026-07-18.md", f.receipts_v0.as_bytes()),
            ],
            0,
        );
        assert_eq!(r0.0, format!("b3:{R0_HEX}"));
        let r1 = merkle_root(
            &[
                ("notes/plan.md", f.plan_v1.as_bytes()),
                ("receipts/2026-07-18.md", f.receipts_v1.as_bytes()),
            ],
            0,
        );
        assert_eq!(r1.0, format!("b3:{R1_HEX}"));
        let r2 = merkle_root(
            &[
                ("notes/plan.md", f.plan_v2.as_bytes()),
                ("receipts/2026-07-18.md", f.receipts_v2.as_bytes()),
            ],
            0,
        );
        assert_eq!(r2.0, format!("b3:{R2_HEX}"));
    }

    /// Gate root 4: the §12.1 wrong-ignore counterfactual. The correct domain
    /// (`.github/` dropped) computes R0; a broken ignore that lets
    /// `.github/README.md` in computes a different root — it cannot pass both.
    #[test]
    fn merkle_root_counterfactual_12_1() {
        let f = merkle_fixtures();
        assert_eq!(GH_README.len(), 11);
        let plan = ("notes/plan.md", f.plan_v0.as_bytes());
        let receipts = ("receipts/2026-07-18.md", f.receipts_v0.as_bytes());
        let correct = merkle_root(&[plan, receipts], 0);
        assert_eq!(correct.0, format!("b3:{R0_HEX}"));
        let wrong = merkle_root(
            &[plan, receipts, (".github/README.md", GH_README.as_bytes())],
            0,
        );
        assert_eq!(wrong.0, format!("b3:{R0_WRONG_HEX}"));
        assert_ne!(correct, wrong, "the ignore decision is load-bearing");
    }

    /// Gate roots 5–6: the §12.3 domain bump pair. v0 keeps `drafts/tmp.md`
    /// (version 0 ⇒ `b3:`); v1 ignores it and bumps the version (⇒ `b3a:`).
    /// v1's surviving set equals R2's, so the hex repeats — yet the tokens never
    /// compare equal.
    #[test]
    fn merkle_root_domain_bump_12_3() {
        let f = merkle_fixtures();
        assert_eq!(DRAFT_TMP.len(), 8);
        let plan = ("notes/plan.md", f.plan_v2.as_bytes());
        let receipts = ("receipts/2026-07-18.md", f.receipts_v2.as_bytes());

        let bump_v0 = merkle_root(
            &[plan, receipts, ("drafts/tmp.md", DRAFT_TMP.as_bytes())],
            0,
        );
        assert_eq!(bump_v0.0, format!("b3:{R_V0_DRAFTS_HEX}"));

        let bump_v1 = merkle_root(&[plan, receipts], 1);
        assert_eq!(bump_v1.0, format!("b3a:{R2_HEX}"));

        let r2 = merkle_root(&[plan, receipts], 0);
        // identical hex …
        assert_eq!(
            bump_v1.0.strip_prefix("b3a:"),
            r2.0.strip_prefix("b3:"),
            "bump_hex_equals_R2",
        );
        // … yet the tokens never compare equal.
        assert_ne!(bump_v1, r2, "different prefix ⇒ tokens never equal");
        assert_ne!(bump_v0, bump_v1);
    }

    /// §9 name truthfulness, the red gate (6b ruling, 2026-08-08): two
    /// DISTINCT non-UTF-8 names produce DISTINCT leaves, therefore distinct
    /// roots. At the pre-fix pin this was inexpressible — the fold took `&str`,
    /// so the fs layer lossy-decoded names first, and both names below decode
    /// to ONE replacement string (`a\u{FFFD}.md`): one leaf, last write wins,
    /// a content change could leave the fingerprint unmoved.
    #[test]
    fn distinct_non_utf8_names_distinct_leaves_9() {
        let first_name: &[u8] = b"a\xFF.md";
        let second_name: &[u8] = b"a\xFE.md";
        // The collapse premise the lossy decode created (the pin's flaw):
        assert_eq!(
            String::from_utf8_lossy(first_name),
            String::from_utf8_lossy(second_name),
            "lossy decode maps both names to one string — why it is banned from the hash path"
        );
        let content: &[u8] = b"# one\n";
        let one = merkle_root(&[(first_name, content)], 0);
        let two = merkle_root(&[(second_name, content)], 0);
        assert_ne!(
            one, two,
            "distinct name bytes ⇒ distinct leaves ⇒ distinct roots"
        );
        let both = merkle_root(
            &[(first_name, content), (second_name, b"# two\n" as &[u8])],
            0,
        );
        assert_ne!(both, one, "both members are in the tree — no collapse");
        assert_ne!(both, two, "both members are in the tree — no collapse");
    }

    /// §9 name truthfulness: a `&str` name hashes as its UTF-8 bytes —
    /// identity, not conversion — so every valid-UTF-8 corpus keeps its pinned
    /// fingerprint. R0 is the frozen §12.1 ground truth; the byte-spelled call
    /// must fold the same root.
    #[test]
    fn str_and_byte_names_fold_identically_9() {
        let f = merkle_fixtures();
        let via_str = merkle_root(
            &[
                ("notes/plan.md", f.plan_v0.as_bytes()),
                ("receipts/2026-07-18.md", f.receipts_v0.as_bytes()),
            ],
            0,
        );
        let via_bytes = merkle_root(
            &[
                (b"notes/plan.md" as &[u8], f.plan_v0.as_bytes()),
                (b"receipts/2026-07-18.md" as &[u8], f.receipts_v0.as_bytes()),
            ],
            0,
        );
        assert_eq!(
            via_str, via_bytes,
            "str names are their UTF-8 bytes — identity"
        );
        assert_eq!(via_str.0, format!("b3:{R0_HEX}"));
    }

    /// §4: a backslash inside a name is a NAME byte, never a separator — the
    /// single file `a\b.md` and the nested path `a/b.md` fold different roots.
    #[test]
    fn backslash_is_a_name_byte_4() {
        let flat = merkle_root(&[(r"a\b.md", b"x" as &[u8])], 0);
        let nested = merkle_root(&[("a/b.md", b"x" as &[u8])], 0);
        assert_ne!(flat, nested, "a separator rewrite would collapse these");
    }

    /// §12.3 prefix mapping — the bijective base-26 suffix after `b3`.
    #[test]
    fn root_prefix_bijective_base26() {
        assert_eq!(root_prefix(0), "b3:");
        assert_eq!(root_prefix(1), "b3a:");
        assert_eq!(root_prefix(2), "b3b:");
        assert_eq!(root_prefix(26), "b3z:");
        assert_eq!(root_prefix(27), "b3aa:");
        assert_eq!(root_prefix(28), "b3ab:");
        assert_eq!(root_prefix(52), "b3az:");
        assert_eq!(root_prefix(53), "b3ba:");
        assert_eq!(root_prefix(702), "b3zz:");
        assert_eq!(root_prefix(703), "b3aaa:");
    }

    /// §12.2 "empty dirs pruned": a directory carrying only an empty subdir
    /// folds identically to one that never had it (white-box on the fold).
    #[test]
    fn empty_dir_is_pruned_12_2() {
        let mut base = MerkleDir::default();
        base.entries
            .insert(b"a.md".to_vec(), MerkleEntry::File(leaf_digest(b"x")));
        let mut with_empty = MerkleDir::default();
        with_empty
            .entries
            .insert(b"a.md".to_vec(), MerkleEntry::File(leaf_digest(b"x")));
        with_empty
            .entries
            .insert(b"empty".to_vec(), MerkleEntry::Dir(MerkleDir::default()));
        assert_eq!(
            base.fold(),
            with_empty.fold(),
            "empty dir contributes nothing"
        );
    }

    /// `MerkleDir::insert` collision symmetry (review finding, three teams:
    /// grok G-P3-1 + sonnet P3 + fable F9): a hash domain never mixes a file
    /// and a directory at one name, and the guard must hold in BOTH
    /// directions. The file-prefix arm already ignores `a/b.md` after file
    /// `a`; this gate pins the mirror — a file landing on an existing
    /// DIRECTORY name is ignored, never allowed to silently drop the subtree.
    /// Unreachable from the fs walk (a real tree cannot hold both); pub-API
    /// hygiene.
    #[test]
    fn file_on_dir_collision_preserves_subtree() {
        let subtree_only = merkle_root(&[("a/b.md", b"x" as &[u8])], 0);
        let file_on_dir = merkle_root(&[("a/b.md", b"x" as &[u8]), ("a", b"y" as &[u8])], 0);
        assert_eq!(
            file_on_dir, subtree_only,
            "a file colliding with an existing directory is ignored — the subtree survives"
        );

        // The already-guarded mirror stays: a path under an existing file
        // prefix is ignored.
        let file_only = merkle_root(&[("a", b"y" as &[u8])], 0);
        let dir_under_file = merkle_root(&[("a", b"y" as &[u8]), ("a/b.md", b"x" as &[u8])], 0);
        assert_eq!(
            dir_under_file, file_only,
            "a path under an existing file prefix is ignored"
        );

        // Last write wins on a duplicate PATH — untouched by the guard.
        let second = merkle_root(&[("a", b"y2" as &[u8])], 0);
        let dup = merkle_root(&[("a", b"y1" as &[u8]), ("a", b"y2" as &[u8])], 0);
        assert_eq!(dup, second, "duplicate path: last write still wins");
    }

    /// The §12.2 varint is unsigned LEB128 (single byte below 128).
    #[test]
    fn write_uleb128_matches_spec() {
        let cases: &[(usize, &[u8])] = &[
            (0, &[0x00]),
            (7, &[0x07]),
            (127, &[0x7f]),
            (128, &[0x80, 0x01]),
            (300, &[0xac, 0x02]),
        ];
        for (value, want) in cases {
            let mut out = Vec::new();
            write_uleb128(&mut out, *value);
            assert_eq!(&out, want, "uleb128({value})");
        }
    }
}

/// The block-scalar decoder (card `mrd-frontmatter-block-scalar-decoder-gap`).
///
/// A hand-rolled parser held to a standard is only as good as what it is
/// measured against, so the matrix here is pinned against `PyYAML` in
/// `crates/testsuite/tests/fm_block_scalar.rs`. These unit tests fix
/// the shapes; that one proves they match a real YAML parser.
#[cfg(test)]
mod fm_block_scalar_tests {
    use super::{Chomp, block_header};

    fn read(block: &str, key: &str) -> Option<String> {
        super::fm_value(block, key)
    }

    #[test]
    fn a_header_is_recognized_only_when_it_is_one() {
        for (spelling, literal, chomp) in [
            (">", false, Chomp::Clip),
            ("|", true, Chomp::Clip),
            (">-", false, Chomp::Strip),
            ("|-", true, Chomp::Strip),
            (">+", false, Chomp::Keep),
            ("|+", true, Chomp::Keep),
            ("> # a comment", false, Chomp::Clip),
        ] {
            let header = block_header(spelling).unwrap_or_else(|| panic!("{spelling:?}"));
            assert_eq!(header.literal, literal, "{spelling:?}");
            assert_eq!(header.chomp, chomp, "{spelling:?}");
        }
        assert_eq!(block_header("|2").and_then(|h| h.indent), Some(2));
        // Not headers — a payload after the indicator, or no indicator at all.
        for spelling in ["> foo", "|bar", "plain", "", "[a, b]", "\"x\"", "- item"] {
            assert!(block_header(spelling).is_none(), "{spelling:?}");
        }
    }

    #[test]
    fn a_folded_scalar_folds_breaks_to_spaces_and_clips_to_one_newline() {
        let block = "description: >\n  line one\n  line two\n";
        assert_eq!(
            read(block, "description"),
            Some("line one line two\n".into())
        );
    }

    #[test]
    fn a_literal_scalar_keeps_every_break() {
        let block = "notes: |\n  first\n  second\n  third\n";
        assert_eq!(read(block, "notes"), Some("first\nsecond\nthird\n".into()));
    }

    #[test]
    fn chomping_owns_the_trailing_newlines() {
        assert_eq!(read("k: >-\n  a\n  b\n", "k"), Some("a b".into()));
        assert_eq!(read("k: |-\n  a\n  b\n", "k"), Some("a\nb".into()));
        assert_eq!(read("k: >+\n  a\n\n", "k"), Some("a\n\n".into()));
    }

    #[test]
    fn a_blank_line_survives_folding_and_a_more_indented_line_keeps_its_breaks() {
        assert_eq!(
            read("k: >\n  para one\n\n  para two\n", "k"),
            Some("para one\npara two\n".into())
        );
        assert_eq!(
            read("k: >\n  normal\n    kept as is\n  normal\n", "k"),
            Some("normal\n  kept as is\nnormal\n".into())
        );
    }

    #[test]
    fn the_block_ends_at_the_next_key_and_never_swallows_it() {
        let block = "k: |\n  body\nnext: plain\n";
        assert_eq!(read(block, "k"), Some("body\n".into()));
        assert_eq!(read(block, "next"), Some("plain".into()));
    }

    #[test]
    fn an_explicit_indentation_indicator_is_honoured() {
        // With `|2`, the deeper indentation is CONTENT, not a more-indented line.
        assert_eq!(
            read("k: |2\n    a\n    b\n", "k"),
            Some("  a\n  b\n".into())
        );
    }

    #[test]
    fn a_header_with_no_content_publishes_the_empty_string_not_the_indicator() {
        assert_eq!(read("k: >\nnext: x\n", "k"), Some(String::new()));
        assert_eq!(read("k: |\n", "k"), Some(String::new()));
    }

    #[test]
    fn every_other_shape_reads_exactly_as_before() {
        assert_eq!(read("k: plain\n", "k"), Some("plain".into()));
        assert_eq!(read("k: \"q\"\n", "k"), Some("q".into()));
        assert_eq!(read("k: [a, b]\n", "k"), Some("[a, b]".into()));
        assert_eq!(read("k:\n  - a\n  - b\n", "k"), Some("[a, b]".into()));
        assert_eq!(read("k:\n", "k"), Some(String::new()));
        assert_eq!(
            read("k: - not a list item\n", "k"),
            Some("- not a list item".into())
        );
    }

    /// Face A (the flat map behind `read`'s `props[]`) now answers the same as
    /// Face B — the whole point of the card.
    #[test]
    fn the_flat_map_and_fm_value_agree_on_every_shape() {
        let raw = "---\nfolded: >\n  a\n  b\nliteral: |\n  x\n  y\nplain: p\nlist:\n  - i\n---\n\n# Body\n";
        let doc = crate::build(raw.to_string(), syntax::parse(raw));
        let map = match &doc.root.children[0].kind {
            crate::NodeKind::Frontmatter { map } => map.clone(),
            other => panic!("expected frontmatter, got {other:?}"),
        };
        let block = &raw[doc.root.children[0].span.clone()];
        for key in ["folded", "literal", "plain"] {
            let face_a = map.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
            let face_b = crate::fm_value(block, key);
            assert_eq!(face_a, face_b, "the two faces must agree on {key:?}");
        }
        assert_eq!(
            map.0
                .iter()
                .find(|(k, _)| k == "folded")
                .map(|(_, v)| v.as_str()),
            Some("a b\n"),
            "the flat map stopped publishing the indicator byte"
        );
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod node_layout_tests {
    #[test]
    fn corpus_index_from_sorted_aliases_matches_insert_ordered() {
        let samples = [
            (
                "b/note.md",
                "---\naliases: [Shared, Alpha, alpha]\n---\n# B\n",
            ),
            ("a/note.md", "---\naliases: [shared, Beta]\n---\n# A\n"),
            ("c/unique.md", "# Plain\n"),
            ("a/Sub/NOTE.md", "---\nalias: gamma\n---\n# Sub\n"),
            ("z/dup.md", "---\naliases: [dup, dup, beta]\n---\n# Z\n"),
        ];
        let mut ordered = crate::CorpusIndex::new();
        let mut entries: Vec<(&str, Vec<String>)> = Vec::new();
        for (path, text) in samples {
            let doc = crate::build(text.to_owned(), syntax::parse(text));
            ordered.insert_ordered(path, &doc);
            entries.push((path, crate::doc_aliases(&doc)));
        }
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let bulk = crate::CorpusIndex::from_sorted_aliases(
            entries.iter().map(|(p, a)| (*p, a.as_slice())),
        );
        assert_eq!(bulk, ordered);
        entries.reverse();
        let bulk_rev = crate::CorpusIndex::from_sorted_aliases(
            entries.iter().map(|(p, a)| (*p, a.as_slice())),
        );
        assert_eq!(bulk_rev, ordered);
    }

    #[test]
    fn corpus_index_secondary_prefix_yields_on_whole_segments_and_tracks_heap() {
        let empty = crate::build(String::new(), syntax::parse(""));
        let domain_doc = crate::build(
            "---\nsecondary:\n  - \"past/\"\n---\n# Domain\n".to_owned(),
            syntax::parse("---\nsecondary:\n  - \"past/\"\n---\n# Domain\n"),
        );

        let mut idx = crate::CorpusIndex::new();
        idx.insert("past/ab/id1/id1.md", &empty);
        idx.insert("past-other/id2.md", &empty);
        idx.insert("past/cd/id2.md", &empty);
        idx.insert("past/ef/onlypast.md", &empty);
        idx.insert("live/id1/id1.md", &empty);
        idx.insert(crate::DOMAIN_CONFIG_PATH, &domain_doc);

        assert_eq!(idx.secondary_prefixes(), &["past/"]);
        // Primary wins unambiguously, even from inside the secondary folder.
        assert_eq!(idx.linkpath_candidates("id1"), vec!["live/id1/id1.md"]);
        assert_eq!(
            idx.resolve_linkpath("id1", "past/ab/id1/sibling.md"),
            Some("live/id1/id1.md".to_owned())
        );
        // Whole-segment boundary: `past-other/` is NOT under `past/`, so `past/` yields to it.
        assert_eq!(idx.linkpath_candidates("id2"), vec!["past-other/id2.md"]);
        // Past-only remains reachable.
        assert_eq!(
            idx.linkpath_candidates("onlypast"),
            vec!["past/ef/onlypast.md"]
        );
        // Removing `meridian/domain.md` clears secondary prefixes.
        let before_drop = idx.clone();
        assert_eq!(idx.heap_bytes_delta(&[&before_drop]), 0);
        idx.remove(crate::DOMAIN_CONFIG_PATH, &domain_doc);
        assert_eq!(idx.secondary_prefixes(), [] as [String; 0]);
        assert_eq!(idx.linkpath_candidates("id1").len(), 2);
    }

    #[test]
    fn secondary_prefixes_handle_inline_comments_in_value_and_multiline_flow() {
        // Block-list items joined by `fm_value` into `[item1 # comment, item2]`.
        assert_eq!(
            crate::parse_secondary_value("[\"past/\"  # older copy, \"archive/\"]"),
            vec!["archive/", "past/"]
        );
        // Trailing comment after flow list close bracket.
        assert_eq!(
            crate::parse_secondary_value("[\"archive/old/\", 'past/'] # trailing [note]"),
            vec!["archive/old/", "past/"]
        );
        // Multiline flow list with inline comments and column-0 closing bracket.
        let multiline_col0 = "version: 2\nsecondary: [\n  \"past/\", # older copy\n  # full-line comment\n  \"archive/\"\n]\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(multiline_col0),
            vec!["archive/", "past/"]
        );
        // Multiline flow list with indented closing bracket.
        let multiline_indented =
            "version: 2\nsecondary: [\n  \"past/\", # older copy\n  \"archive/\" # second\n  ]\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(multiline_indented),
            vec!["archive/", "past/"]
        );
        // Flow list opening on the line below the key, with inline comments.
        let flow_below = "version: 2\nsecondary:\n  [ # open\n    \"past/\", # older copy\n    \"archive/\"\n  ]\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(flow_below),
            vec!["archive/", "past/"]
        );
    }

    #[test]
    fn secondary_prefixes_parser_and_fm_value_agree_on_comments_commas_apostrophes_and_quoted_hash()
    {
        // 1. Block list with inline comments containing commas and apostrophes.
        let block_comments = "---\nversion: 2\nsecondary:\n  - \"past/\"  # older, legacy copy\n  - \"archive/\"  # don't touch\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(block_comments),
            vec!["archive/", "past/"],
            "parse_secondary_prefixes_yaml must not invent phantom prefixes from block comment commas/apostrophes"
        );
        let fm_block = crate::fm_value(block_comments, "secondary").expect("fm_value");
        assert_eq!(
            crate::parse_secondary_value(&fm_block),
            vec!["archive/", "past/"],
            "fm_value -> parse_secondary_value parity on block comments (got fm_block={fm_block:?})"
        );

        // 2. Multiline flow list with inline comments, commas/apostrophes, and col-0 `]`.
        let multiline_flow = "---\nversion: 2\nsecondary: [\n  \"past/\", # older, legacy copy\n  # full-line comment\n  \"archive/\" # don't touch\n] # trailing\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(multiline_flow),
            vec!["archive/", "past/"]
        );
        let fm_flow = crate::fm_value(multiline_flow, "secondary").expect("fm_value");
        assert_eq!(
            crate::parse_secondary_value(&fm_flow),
            vec!["archive/", "past/"],
            "fm_value -> parse_secondary_value parity on multiline flow with col-0 `]` (got fm_flow={fm_flow:?})"
        );

        // 3. Quoted scalar containing `#` must not truncate at `#`.
        let quoted_hash = "---\nsecondary: \"dir#1/\"\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(quoted_hash),
            vec!["dir#1/"],
            "quoted scalar with # must keep #1"
        );
        let flow_hash = "---\nsecondary: [\"dir#1/\", \"past/\"] # trailing\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(flow_hash),
            vec!["dir#1/", "past/"]
        );
    }

    #[test]
    fn resolve_ref_does_not_leak_ambient_from_dir_into_mounted_root() {
        let empty = std::sync::Arc::new(crate::build(String::new(), syntax::parse("")));
        let mut ambient = crate::Docs::new();
        ambient.insert(
            "past/a1/id1/caller.md".to_owned(),
            std::sync::Arc::clone(&empty),
        );

        let mut remote = crate::Docs::new();
        remote.insert("live/id1.md".to_owned(), std::sync::Arc::clone(&empty));
        remote.insert(
            "past/a1/id1/id1.md".to_owned(),
            std::sync::Arc::clone(&empty),
        );

        let mount = addr::MountName::parse("remote").unwrap();
        let mounts = addr::MountSet::new([mount.clone()]);
        let corpus = crate::RootedCorpus::ambient(&ambient).with_root(mount.clone(), &remote);
        let ambient_idx = crate::CorpusIndex::new();

        // Ambient caller sits in `past/a1/id1/`, which happens to match a folder
        // inside `remote`, but `remote` shares no sibling directory hierarchy with
        // ambient: shortest path `live/id1.md` must win identically from any ambient `from`.
        let from_top = ambient_idx.resolve_ref("remote:id1", "top.md", &corpus, &mounts);
        let from_matching_dir =
            ambient_idx.resolve_ref("remote:id1", "past/a1/id1/caller.md", &corpus, &mounts);
        assert_eq!(
            from_matching_dir, from_top,
            "ambient caller directory must not affect resolution inside a foreign mounted root"
        );
    }

    /// PR #767 R1 P1 #1 (`model/lib.rs:4198`, LIVE ON ALL NOTES): `fm_flow_join`
    /// must preserve Obsidian flow tag lists `tags: [#a, #b]` (and match block
    /// list parity) while still stripping trailing comments after `]`.
    #[test]
    fn pr767_r1_p1_1_fm_flow_join_preserves_obsidian_flow_tags() {
        let raw = "---\ntags: [#a, #b] # trailing comment\n---\n# Note\n";
        let doc = crate::build(raw.to_owned(), syntax::parse(raw));
        let fm = crate::find_frontmatter(&doc.root).expect("fm");
        let fm_text = &doc.raw[fm.span.clone()];
        assert_eq!(
            crate::fm_value(fm_text, "tags").as_deref(),
            Some("[#a, #b]"),
            "fm_value must not truncate flow tag list at `#b`"
        );
        assert_eq!(
            crate::fm_tags(fm_text, "tags"),
            vec!["a", "b"],
            "fm_tags must extract both #a and #b from flow list"
        );
        let block = "---\ntags:\n  - #a # comment\n  - #b\n---\n# Note\n";
        assert_eq!(
            crate::fm_tags(block, "tags"),
            vec!["a", "b"],
            "block list tags must match flow list parity"
        );
    }

    /// PR #767 R1 P1 #2 (`model/lib.rs:4543-4646`, LIVE ON ALL NOTES): YAML
    /// quote scanning must not enter quote mode at mid-word apostrophes
    /// (`aliases: [Bob's Note]`, `secondary: [team's-past/, archive/]`) and
    /// must honor `\"` and `''` escapes inside quoted scalars.
    #[test]
    fn pr767_r1_p1_2_quote_scanner_handles_apostrophes_and_escapes() {
        // Plain scalar apostrophe in aliases must close at `]` and not swallow indented lines.
        let alias_yaml = "---\naliases: [Bob's Note]\n  continued: nope\ntitle: Ok\n---\n";
        assert_eq!(
            crate::fm_value(alias_yaml, "aliases").as_deref(),
            Some("[Bob's Note]"),
            "apostrophe in plain flow scalar must not hide closing `]`"
        );
        let alias_space_apo = "---\naliases: [Bob 'n' Sue]\n  continued: nope\n---\n";
        assert_eq!(
            crate::fm_value(alias_space_apo, "aliases").as_deref(),
            Some("[Bob 'n' Sue]")
        );

        // Plain scalar apostrophe in secondary: flow list.
        let sec_apo = "---\nsecondary: [team's-past/, archive/]\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(sec_apo),
            vec!["archive/", "team's-past/"]
        );

        // Escaped `\"` in double-quoted flow/block items and `''` in single-quoted items.
        let sec_dq_esc = "---\nsecondary: [\"a\\\"b/\", \"past/\"] # note\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(sec_dq_esc),
            vec!["a\"b/", "past/"]
        );
        let sec_single_esc = "---\nsecondary: ['it''s/', 'past/'] # note\n---\n";
        assert_eq!(
            crate::parse_secondary_prefixes_yaml(sec_single_esc),
            vec!["it's/", "past/"]
        );
        let block_esc = "---\nnotes:\n  - \"say \\\"hi\\\" # x\" # trailing\n---\n";
        assert_eq!(
            crate::fm_value(block_esc, "notes").as_deref(),
            Some("[\"say \\\"hi\\\" # x\"]"),
            "escaped quotes in block item must preserve `# x` inside quotes while stripping trailing comment"
        );
    }

    /// PR #767 R1 P1 #3 (`model/lib.rs:4485-4512`): `normalize_secondary_prefixes`
    /// must be idempotent on already-decoded prefixes containing ` #` or leading `#`.
    #[test]
    fn pr767_r1_p1_3_normalize_secondary_prefixes_is_idempotent() {
        let parsed = crate::parse_secondary_prefixes_yaml(
            "---\nsecondary: [\"archive #2/\", \"#archive/\", \"past\"]\n---\n",
        );
        assert_eq!(parsed, vec!["#archive/", "archive #2/", "past/"]);
        assert_eq!(
            crate::normalize_secondary_prefixes(&parsed),
            parsed,
            "normalize_secondary_prefixes must be idempotent on decoded prefixes"
        );
        let mut idx = crate::CorpusIndex::new();
        idx.set_secondary_prefixes(&parsed);
        assert_eq!(
            idx.secondary_prefixes(),
            parsed.as_slice(),
            "CorpusIndex::set_secondary_prefixes must not re-strip decoded `#`"
        );
    }
    /// Every node of every resident tree carries this layout, so a variant that
    /// grows past 32 payload bytes moves the residency ledger's per-node cost.
    #[test]
    fn node_layout_stays_compact() {
        assert!(
            size_of::<crate::NodeKind>() <= 40,
            "NodeKind grew to {} bytes",
            size_of::<crate::NodeKind>()
        );
        assert!(
            size_of::<crate::Node>() <= 120,
            "Node grew to {} bytes",
            size_of::<crate::Node>()
        );
    }
}
