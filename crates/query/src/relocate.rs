//! The move plan (`docs/move.md` §4–§6): the corpus-wide, span-exact
//! reference-rewrite plan for a file or directory move. A plan, never an
//! application — the door (`wire_serve::relocate`) lands it.
//!
//! *Would break* is decided by the address owner itself: every reference is
//! re-resolved through [`CorpusIndex::resolve_linkpath`] against the post-move
//! index (every moved path re-keyed, the referring page at its own post-move
//! path), and only a reference whose answer changed is rewritten. The new
//! spelling is minted at the class the author wrote (full path / shortest
//! unique suffix / bare name), a bare name the move would leave between two
//! files of one basename is the ambiguity refusal, and a link in a file under
//! an immutable prefix is reported instead of rewritten — its `meridian-lock`
//! rows excepted, which the prefix does not reach (`move.md` §6).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use model::{ByteSpan, CorpusIndex, Docs, Document, Node, NodeKind, scan_wikilinks};

use crate::canvas;

/// The `.canvas` carriers of a workspace: workspace-relative path → raw bytes
/// (`move.md` §4 class 5). Never corpus members — the plan reads them as
/// reference carriers and rewrites their node slots in place.
pub type Canvases = BTreeMap<String, Vec<u8>>;

/// Per-file recovery entry carried into [`MoveSpec::resuming_minted`]
/// (`move.md` §9): exact ambient `(link_key -> post-move dest path)` pairs
/// minted by this move, plus an orthogonal `legacy_full_path` flag for
/// pre-upgrade journal entries that predated per-entry `minted` maps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumingMinted {
    pub minted: BTreeMap<String, String>,
    pub legacy_full_path: bool,
}

/// What the caller asks to move — the door has already resolved the into-form
/// and refused the path-level cases (`move.md` §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveSpec {
    /// OLD, workspace-relative, no trailing slash.
    pub old: String,
    /// NEW, workspace-relative, the full destination.
    pub new: String,
    /// OLD is a directory: every corpus member under it moves.
    pub is_dir: bool,
    /// Prefixes never written (`--immutable`), no trailing slash.
    pub immutable: Vec<String>,
    /// The names this root answers to — its declared name and its bound
    /// alias — so a rooted spelling (`name:path`) naming THIS root is
    /// rewritten and one naming another root is left alone.
    pub root_names: Vec<String>,
    /// Recorded minted ambient `(link_key -> post-move dest path)` pairs (plus
    /// orthogonal legacy full-path fallback) per admitted resuming file
    /// (`move.md` §9). Empty on a fresh move.
    pub resuming_minted: BTreeMap<String, ResumingMinted>,
}

/// The link classes a move rewrites in place (`move.md` §4 classes 1–3). The
/// fourth class, a `meridian-lock` row, is not a link slot: it is re-rendered
/// as a whole block ([`LockRewrite`]) and is never a [`Skip`], because an
/// immutable prefix does not reach it (§6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefKind {
    Wikilink,
    Embed,
    /// A `[[…]]` inside the frontmatter block.
    Frontmatter,
    /// A plain `root:path` string inside the frontmatter block naming this root.
    Rooted,
    /// A `.canvas` node slot — a `file` node's path, or a wikilink inside a
    /// text node. The carrier is what the word names: the canvas, not the
    /// shape of the reference inside it.
    Canvas,
}

impl RefKind {
    /// The stable output word.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            RefKind::Wikilink => "wikilink",
            RefKind::Embed => "embed",
            RefKind::Frontmatter => "frontmatter",
            RefKind::Rooted => "rooted",
            RefKind::Canvas => "canvas",
        }
    }
}

/// One byte-span replacement against a file's pre-image: the target slot's
/// bytes (never the fragment or alias around them) and what replaces them. In
/// a canvas, `text` is `new` as a JSON string literal's content — the same
/// spelling, escaped for the carrier it lands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub span: ByteSpan,
    pub text: String,
    pub kind: RefKind,
    /// True for ambient wikilink/embed/frontmatter and `.canvas` text-node
    /// wikilink rewrites; false for rooted spellings (`RefKind::Rooted` or
    /// `root:path` wikilinks) and `.canvas` `file` nodes.
    pub ambient: bool,
    /// When `ambient` is true and this rewrite targeted a page moved by this
    /// move (as opposed to disambiguating a link to an unmoved twin), the
    /// post-move destination path (`mapping[&pre]`) that `new` was minted to
    /// reach. `None` for disambiguation rewrites to unmoved pages and for
    /// non-ambient rewrites.
    pub minted_dest: Option<String>,
    /// The spelling as written.
    pub old: String,
    /// The spelling the door mints.
    pub new: String,
}

/// The page's `meridian-lock` block re-rendered with its stale `object:` rows
/// repointed — one span, the whole fence, and the rows that changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRewrite {
    pub span: ByteSpan,
    pub text: String,
    /// `(old object, new object)` per rewritten row.
    pub rows: Vec<(String, String)>,
}

/// Every edit one page takes: link-slot rewrites plus, at most, one lock
/// re-render. Spans are disjoint by construction — a link node is never inside
/// a fence, and the lock block is a fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRewrite {
    pub path: String,
    pub links: Vec<Rewrite>,
    pub lock: Option<LockRewrite>,
}

impl FileRewrite {
    /// How many link rewrites of `kind` this page takes.
    #[must_use]
    pub fn count(&self, kind: RefKind) -> usize {
        self.links.iter().filter(|r| r.kind == kind).count()
    }

    /// How many lock rows this page repoints.
    #[must_use]
    pub fn lock_rows(&self) -> usize {
        self.lock.as_ref().map_or(0, |l| l.rows.len())
    }

    /// The page's new bytes: every edit applied to `raw`, the pre-image the
    /// spans index.
    #[must_use]
    pub fn apply(&self, raw: &str) -> String {
        let mut edits: Vec<(&ByteSpan, &str)> = self
            .links
            .iter()
            .map(|r| (&r.span, r.text.as_str()))
            .collect();
        if let Some(lock) = &self.lock {
            edits.push((&lock.span, lock.text.as_str()));
        }
        edits.sort_by_key(|(span, _)| span.start);
        let mut out = String::with_capacity(raw.len());
        let mut at = 0;
        for (span, text) in edits {
            out.push_str(&raw[at..span.start]);
            out.push_str(text);
            at = span.end;
        }
        out.push_str(&raw[at..]);
        out
    }
}

/// A reference in a file under an immutable prefix that would break — reported,
/// never rewritten (`move.md` §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub path: String,
    /// 1-based line of the reference.
    pub line: usize,
    pub kind: RefKind,
    pub old: String,
    /// The spelling the door would have minted.
    pub new: String,
}

/// A bare spelling the move would leave resolving between two files of one
/// name (`move.md` §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ambiguity {
    pub source: String,
    pub linkpath: String,
    pub candidates: Vec<String>,
}

/// The link census: how many ambient references resolve and how many dangle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkCensus {
    pub resolved: usize,
    pub dangling: usize,
}

impl LinkCensus {
    fn tally(&mut self, resolved: bool) {
        if resolved {
            self.resolved += 1;
        } else {
            self.dangling += 1;
        }
    }
}

/// The whole plan (`move.md` §7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovePlan {
    /// Every corpus member that moves, `(from, to)`.
    pub renames: Vec<(String, String)>,
    pub rewrites: Vec<FileRewrite>,
    /// The `.canvas` carriers rewritten (§4 class 5), kept apart from
    /// `rewrites` because they are not corpus members: there is no document to
    /// seal and no stored-form guard to run, so the door lands their raw bytes
    /// through a different write. Their edits have the same shape.
    pub canvases: Vec<FileRewrite>,
    pub immutable: Vec<Skip>,
    pub ambiguous: Vec<Ambiguity>,
    /// Pages whose `meridian-lock` block does not parse: their rows could not
    /// be read, so none were repointed.
    pub lock_unreadable: Vec<String>,
    /// Canvases the plan could not read — not UTF-8, not JSON, or holding no
    /// `nodes` array. Nothing in them was rewritten and nothing counted.
    pub canvas_unreadable: Vec<String>,
    pub before: LinkCensus,
    /// The census the plan predicts, simulated over the post-move index.
    pub after: LinkCensus,
}

impl MovePlan {
    /// Link-slot rewrites across every page.
    #[must_use]
    pub fn links_rewritten(&self) -> usize {
        self.rewrites.iter().map(|f| f.links.len()).sum()
    }

    /// Lock rows repointed across every page.
    #[must_use]
    pub fn lock_rows_rewritten(&self) -> usize {
        self.rewrites.iter().map(FileRewrite::lock_rows).sum()
    }

    /// Canvas node slots rewritten across every carrier.
    #[must_use]
    pub fn canvas_nodes_rewritten(&self) -> usize {
        self.canvases.iter().map(|f| f.links.len()).sum()
    }
}

/// Is `path` under `prefix` — equal to it, or inside it as a directory?
#[must_use]
pub fn under_prefix(prefix: &str, path: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// Plan the move: nothing is applied.
#[must_use]
pub fn plan(index: &CorpusIndex, docs: &Docs, canvases: &Canvases, spec: &MoveSpec) -> MovePlan {
    prepare(index, docs, canvases, spec).plan
}

/// A plan with what it takes to bring its page rewrites to a corpus that moved
/// after it was made ([`Prepared::refresh`]).
#[derive(Debug)]
pub struct Prepared {
    pub plan: MovePlan,
    mapping: BTreeMap<String, String>,
    /// Precomputed set of move destinations (`mapping.values()`) for O(1)
    /// retry-guard membership checks in [`Ctx::decide`].
    destinations: HashSet<String>,
    /// The post-move index.
    after: CorpusIndex,
    /// The index buckets the plan's answers were read from, as lookup keys:
    /// every name a reference to a moved page can resolve through, before or
    /// after the move, and every name a link held by a moved page asks for.
    /// Outside them the two indexes hold the same rows, so a reference there
    /// keeps its spelling whatever joins or leaves its bucket.
    keys: BTreeSet<String>,
}

impl Prepared {
    /// The rewrites of the `touched` pages — each path whose page changed,
    /// joined or left the corpus between `was`, which this plan was made over,
    /// and `docs`/`index` — as `(path, its rewrite now)`. Every other page's
    /// rewrite stands as planned. The plan itself, its census included, still
    /// describes `was`.
    ///
    /// `None` when the change can reach a page that did not itself change, or
    /// refuses the move: the caller plans again over `docs`. One call per
    /// plan; the post-move index is patched in place.
    #[must_use]
    pub fn refresh(
        &mut self,
        spec: &MoveSpec,
        was: &Docs,
        index: &CorpusIndex,
        docs: &Docs,
        touched: &[String],
    ) -> Option<Vec<(String, Option<FileRewrite>)>> {
        if self.after.secondary_prefixes() != index.secondary_prefixes() {
            return None;
        }
        for path in touched {
            let (before, now) = (was.get(path), docs.get(path));
            let old_aliases = before.map(|d| model::doc_aliases(d)).unwrap_or_default();
            let new_aliases = now.map(|d| model::doc_aliases(d)).unwrap_or_default();
            let member_moved = before.is_some() != now.is_some();
            if !member_moved && old_aliases == new_aliases {
                continue;
            }
            // OLD's own member set or names: the mapping, or the ways to reach
            // a moved page, are no longer the plan's.
            if under_prefix(&spec.old, path) {
                return None;
            }
            let mut renamed = old_aliases
                .iter()
                .filter(|a| !new_aliases.contains(a))
                .chain(new_aliases.iter().filter(|a| !old_aliases.contains(a)));
            if renamed.any(|key| {
                self.keys.contains(key)
                    || key
                        .rsplit_once('/')
                        .is_some_and(|(_, base)| self.keys.contains(base))
            }) || (member_moved && self.keys.contains(&model::basename_lc(path)))
            {
                return None;
            }
            if before.is_some() {
                self.after.remove_aliases(path, &old_aliases);
            }
            if let Some(doc) = now {
                self.after.insert_ordered(path, doc);
            }
        }
        let ctx = Ctx {
            index,
            after: &self.after,
            docs,
            mapping: &self.mapping,
            destinations: &self.destinations,
            spec,
        };
        let mut out = Vec::with_capacity(touched.len());
        for path in touched {
            let mut page = MovePlan::default();
            if let Some(doc) = docs.get(path) {
                ctx.plan_page(path, doc, &mut page);
            }
            if !page.ambiguous.is_empty() {
                return None;
            }
            out.push((path.clone(), page.rewrites.pop()));
        }
        Some(out)
    }
}

/// [`Prepared::keys`] for a mapping: each name with its last segment, because
/// a qualified spelling is looked up by its basename first.
fn answer_keys(
    docs: &Docs,
    canvases: &Canvases,
    spec: &MoveSpec,
    mapping: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut add = |key: String| {
        if let Some((_, base)) = key.rsplit_once('/') {
            keys.insert(base.to_owned());
        }
        keys.insert(key);
    };
    for (old, new) in mapping {
        add(model::basename_lc(old));
        add(model::basename_lc(new));
        let Some(doc) = docs.get(old) else { continue };
        model::doc_aliases(doc).into_iter().for_each(&mut add);
        for occ in occurrences(doc) {
            add(model::link_key(&occ.target));
        }
    }
    for (path, bytes) in canvases {
        if map_string_path(spec, path).is_none() {
            continue;
        }
        let Some(slots) = std::str::from_utf8(bytes).ok().and_then(canvas::slots) else {
            continue;
        };
        for slot in &slots.texts {
            for link in scan_wikilinks(&slot.value) {
                add(model::link_key(&link.target));
            }
        }
    }
    keys
}

/// Build the post-move index: unmoved pages in path order, then each moved page
/// at its sorted destination.
fn build_after_index(
    index: &CorpusIndex,
    docs: &Docs,
    mapping: &BTreeMap<String, String>,
) -> CorpusIndex {
    let mut after = CorpusIndex::new();
    for (path, doc) in docs {
        if !mapping.contains_key(path) {
            after.insert(path, doc);
        }
    }
    for (old, new) in mapping {
        if let Some(doc) = docs.get(old) {
            after.insert_ordered(new, doc);
        }
    }
    if !docs.contains_key(model::DOMAIN_CONFIG_PATH)
        && !mapping
            .values()
            .any(|dest| dest == model::DOMAIN_CONFIG_PATH)
        && !index.secondary_prefixes().is_empty()
    {
        after.set_secondary_prefixes(index.secondary_prefixes());
    }
    after
}

fn legacy_full_path_matches(
    after: &CorpusIndex,
    destinations: &HashSet<String>,
    target: &str,
    src_after: &str,
) -> bool {
    let target_key = model::link_key(target);
    split_md(target).0.contains('/')
        && after
            .resolve_linkpath(target, src_after)
            .is_some_and(|dest| {
                destinations.contains(&dest) && target_key == model::link_key(&dest)
            })
}

fn minted_dest_still_clean(
    after: &CorpusIndex,
    target: &str,
    src_after: &str,
    recorded_dest: &str,
) -> bool {
    if split_md(target).0.contains('/') {
        after.resolve_linkpath(target, src_after).as_deref() == Some(recorded_dest)
    } else {
        after.linkpath_candidates(target).as_slice() == [recorded_dest]
    }
}

/// Among outside-edited journaled paths (`live != pre && live != post`), return
/// those carrying NO unrewritten ambient link to a moved page that [`Ctx::decide`]
/// would rewrite or refuse (excluding links already minted by this move per
/// `edited[path]` — even if a competing twin later appeared so
/// `decide_resuming_minted` will upgrade or refuse them — and links
/// intentionally kept as `Decision::Keep`), NO unrewritten rooted wikilink,
/// `frontmatter_rooted` string, or `meridian-lock` row pointing at a moved
/// page, and — for `.canvas` files — carrying NO unrewritten `file` node
/// pointing under `OLD`. Paths absent from both `docs` and readable `canvases`
/// are conservatively excluded.
#[must_use]
pub fn resolve_edited_resuming(
    index: &CorpusIndex,
    docs: &Docs,
    canvases: &Canvases,
    spec: &MoveSpec,
    edited: &BTreeMap<String, ResumingMinted>,
) -> BTreeSet<String> {
    let mut admitted = BTreeSet::new();
    if edited.is_empty() {
        return admitted;
    }
    let mapping = mapping_of(docs, spec);
    let after = build_after_index(index, docs, &mapping);
    let destinations: HashSet<String> = mapping.values().cloned().collect();
    let ctx = Ctx {
        index,
        after: &after,
        docs,
        mapping: &mapping,
        destinations: &destinations,
        spec,
    };
    let is_unrewritten = |target: &str, src: &str, src_after: &str, entry: &ResumingMinted| {
        if addr::head_carries_root_separator(target) {
            return !matches!(ctx.decide_rooted(src, target), Decision::Keep);
        }
        let target_key = model::link_key(target);
        // Any recorded minted key for a moved destination is owned by
        // `decide_resuming_minted` (even if a competing twin now steals
        // `after.resolve_linkpath`); never fall through to
        // `index.resolve_linkpath` here and disqualify the file.
        if entry
            .minted
            .get(&target_key)
            .is_some_and(|dest| destinations.contains(dest))
        {
            return false;
        }
        if entry.legacy_full_path
            && legacy_full_path_matches(&after, &destinations, target, src_after)
        {
            return false;
        }
        let Some(pre) = index.resolve_linkpath(target, src) else {
            return false;
        };
        let Some(expected) = mapping.get(&pre) else {
            return false;
        };
        let old_base_lc = model::basename_lc(&pre);
        let renamed_bare = !split_md(target).0.contains('/')
            && model::link_key(target) == old_base_lc
            && old_base_lc != model::basename_lc(expected);
        renamed_bare
            || after.resolve_linkpath(target, src_after).as_deref() != Some(expected.as_str())
    };
    for (path, entry) in edited {
        if let Some(doc) = docs.get(path) {
            let src_after = mapped(&mapping, path);
            let has_unrewritten_link = occurrences(doc)
                .into_iter()
                .any(|occ| is_unrewritten(&occ.target, path, &src_after, entry));
            if has_unrewritten_link {
                continue;
            }
            let has_unrewritten_fm_rooted = frontmatter_span(doc).is_some_and(|fm| {
                frontmatter_rooted(&doc.raw, fm, &spec.root_names)
                    .into_iter()
                    .any(|occ| map_string_path(spec, &occ.path).is_some())
            });
            if has_unrewritten_fm_rooted {
                continue;
            }
            let has_unrewritten_lock = matches!(lock::find(doc), Ok(Some(found)) if found
                .lock
                .pins
                .iter()
                .any(|pin| ctx.repoint_object(path, &pin.object).is_some()));
            if !has_unrewritten_lock {
                admitted.insert(path.clone());
            }
        } else if let Some(bytes) = canvases.get(path)
            && let Ok(raw) = std::str::from_utf8(bytes)
            && let Some(slots) = canvas::slots(raw)
        {
            let has_unrewritten_file = slots
                .files
                .iter()
                .any(|slot| map_string_path(spec, &slot.value).is_some());
            if has_unrewritten_file {
                continue;
            }
            let src_after = map_string_path(spec, path).unwrap_or_else(|| path.clone());
            let has_unrewritten = slots
                .texts
                .iter()
                .flat_map(|slot| scan_wikilinks(&slot.value))
                .any(|link| is_unrewritten(&link.target, path, &src_after, entry));
            if !has_unrewritten {
                admitted.insert(path.clone());
            }
        }
    }
    admitted
}

/// [`plan`], kept with what [`Prepared::refresh`] needs.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn prepare(index: &CorpusIndex, docs: &Docs, canvases: &Canvases, spec: &MoveSpec) -> Prepared {
    let mapping = mapping_of(docs, spec);
    let after = build_after_index(index, docs, &mapping);
    let after_keys: BTreeSet<String> = docs.keys().map(|p| mapped(&mapping, p)).collect();
    let destinations: HashSet<String> = mapping.values().cloned().collect();
    let ctx = Ctx {
        index,
        after: &after,
        docs,
        mapping: &mapping,
        destinations: &destinations,
        spec,
    };

    let mut plan = MovePlan {
        renames: mapping
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect(),
        ..MovePlan::default()
    };

    for (path, doc) in docs {
        ctx.plan_page(path, doc, &mut plan);
    }

    // Class 5 — `.canvas` carriers (`move.md` §4). A canvas is not a corpus
    // member, so nothing above has seen it: its `file` nodes are paths mapped
    // across the move whether or not they name a page, and its text nodes'
    // wikilinks take class 1's rules with the canvas as their source.
    for (path, bytes) in canvases {
        let frozen = spec.immutable.iter().any(|p| under_prefix(p, path));
        // A canvas is not in the mapping — that is corpus members only — so
        // where THIS file lands is the move applied to its own path. A canvas
        // inside a moved directory travels with it, and its bare links must be
        // judged from the directory it will sit in.
        let src_after = map_string_path(spec, path).unwrap_or_else(|| path.clone());
        let Ok(raw) = std::str::from_utf8(bytes) else {
            plan.canvas_unreadable.push(path.clone());
            continue;
        };
        let Some(slots) = canvas::slots(raw) else {
            plan.canvas_unreadable.push(path.clone());
            continue;
        };
        let mut file = FileRewrite {
            path: path.clone(),
            links: Vec::new(),
            lock: None,
        };

        for slot in &slots.files {
            // A `file` node naming a non-markdown file is rewritten and not
            // counted: the census is the md-only link projection (`wire
            // §12.1`), where `![[diagram.png]]` already stands outside.
            let counted = split_md(&slot.value).1;
            if counted {
                plan.before.tally(docs.contains_key(&slot.value));
            }
            let spelled_after = match map_string_path(spec, &slot.value) {
                None => slot.value.clone(),
                Some(new) if frozen => {
                    plan.immutable.push(Skip {
                        path: path.clone(),
                        line: line_of(raw, slot.raw.start),
                        kind: RefKind::Canvas,
                        old: slot.value.clone(),
                        new,
                    });
                    slot.value.clone()
                }
                Some(new) => {
                    file.links.push(Rewrite {
                        span: slot.raw.clone(),
                        text: canvas::escape(&new),
                        kind: RefKind::Canvas,
                        ambient: false,
                        minted_dest: None,
                        old: slot.value.clone(),
                        new: new.clone(),
                    });
                    new
                }
            };
            if counted {
                plan.after.tally(after_keys.contains(&spelled_after));
            }
        }

        for slot in &slots.texts {
            for link in scan_wikilinks(&slot.value) {
                let span = slot.raw_span(link.range.start, link.range.end);
                let ambient = !addr::head_carries_root_separator(&link.target);
                if ambient {
                    plan.before
                        .tally(index.resolve_linkpath(&link.target, path).is_some());
                }
                let spelled_after = match ctx.decide(path, &src_after, &link.target) {
                    Decision::Keep => link.target.clone(),
                    Decision::Rewrite { new, minted_dest } => {
                        if frozen {
                            plan.immutable.push(Skip {
                                path: path.clone(),
                                line: line_of(raw, span.start),
                                kind: RefKind::Canvas,
                                old: link.target.clone(),
                                new,
                            });
                            link.target.clone()
                        } else {
                            file.links.push(Rewrite {
                                span,
                                text: canvas::escape(&new),
                                kind: RefKind::Canvas,
                                ambient,
                                minted_dest,
                                old: link.target.clone(),
                                new: new.clone(),
                            });
                            new
                        }
                    }
                    Decision::Ambiguous(candidates) => {
                        if frozen {
                            plan.immutable.push(Skip {
                                path: path.clone(),
                                line: line_of(raw, span.start),
                                kind: RefKind::Canvas,
                                old: link.target.clone(),
                                new: ctx.full_form(path, &link.target),
                            });
                        } else {
                            plan.ambiguous.push(Ambiguity {
                                source: path.clone(),
                                linkpath: link.target.clone(),
                                candidates,
                            });
                        }
                        link.target.clone()
                    }
                };
                if ambient {
                    plan.after
                        .tally(after.resolve_linkpath(&spelled_after, &src_after).is_some());
                }
            }
        }

        if !file.links.is_empty() {
            plan.canvases.push(file);
        }
    }
    let keys = answer_keys(docs, canvases, spec, &mapping);
    Prepared {
        plan,
        mapping,
        destinations,
        after,
        keys,
    }
}

/// The census over a corpus as it stands: every ambient body and frontmatter
/// link of a page, plus every canvas node reference — a text node's wikilinks
/// and a `file` node naming a markdown path. The read-back half of a receipt,
/// and the reason a canvas left stale reads as a loss instead of as no change.
///
/// A canvas the scan cannot read contributes nothing, on both sides of a move.
#[must_use]
pub fn link_census(index: &CorpusIndex, docs: &Docs, canvases: &Canvases) -> LinkCensus {
    let mut census = LinkCensus::default();
    for (path, doc) in docs {
        for occ in occurrences(doc) {
            if addr::head_carries_root_separator(&occ.target) {
                continue;
            }
            census.tally(index.resolve_linkpath(&occ.target, path).is_some());
        }
    }
    for (path, bytes) in canvases {
        let Some(slots) = std::str::from_utf8(bytes).ok().and_then(canvas::slots) else {
            continue;
        };
        for slot in &slots.files {
            if split_md(&slot.value).1 {
                census.tally(docs.contains_key(&slot.value));
            }
        }
        for slot in &slots.texts {
            for link in scan_wikilinks(&slot.value) {
                if addr::head_carries_root_separator(&link.target) {
                    continue;
                }
                census.tally(index.resolve_linkpath(&link.target, path).is_some());
            }
        }
    }
    census
}

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

struct Ctx<'a> {
    index: &'a CorpusIndex,
    after: &'a CorpusIndex,
    docs: &'a Docs,
    mapping: &'a BTreeMap<String, String>,
    destinations: &'a HashSet<String>,
    spec: &'a MoveSpec,
}

enum Decision {
    Keep,
    Rewrite {
        new: String,
        minted_dest: Option<String>,
    },
    Ambiguous(Vec<String>),
}

impl Ctx<'_> {
    /// Everything the plan says about one page, added to `plan`.
    #[allow(clippy::too_many_lines)]
    fn plan_page(&self, path: &str, doc: &Document, plan: &mut MovePlan) {
        let frozen = self.spec.immutable.iter().any(|p| under_prefix(p, path));
        let src_after = mapped(self.mapping, path);
        let mut file = FileRewrite {
            path: path.to_owned(),
            links: Vec::new(),
            lock: None,
        };

        for occ in occurrences(doc) {
            let ambient = !addr::head_carries_root_separator(&occ.target);
            if ambient {
                plan.before
                    .tally(self.index.resolve_linkpath(&occ.target, path).is_some());
            }
            let spelled_after = match self.decide(path, &src_after, &occ.target) {
                Decision::Keep => occ.target.clone(),
                Decision::Rewrite { new, minted_dest } => {
                    if frozen {
                        plan.immutable.push(Skip {
                            path: path.to_owned(),
                            line: line_of(&doc.raw, occ.slot.start),
                            kind: occ.kind,
                            old: occ.target.clone(),
                            new,
                        });
                        occ.target.clone()
                    } else {
                        file.links.push(Rewrite {
                            span: occ.slot.clone(),
                            text: new.clone(),
                            kind: occ.kind,
                            ambient,
                            minted_dest,
                            old: occ.target.clone(),
                            new: new.clone(),
                        });
                        new
                    }
                }
                Decision::Ambiguous(candidates) => {
                    if frozen {
                        plan.immutable.push(Skip {
                            path: path.to_owned(),
                            line: line_of(&doc.raw, occ.slot.start),
                            kind: occ.kind,
                            old: occ.target.clone(),
                            new: self.full_form(path, &occ.target),
                        });
                    } else {
                        plan.ambiguous.push(Ambiguity {
                            source: path.to_owned(),
                            linkpath: occ.target.clone(),
                            candidates,
                        });
                    }
                    occ.target.clone()
                }
            };
            if ambient {
                plan.after.tally(
                    self.after
                        .resolve_linkpath(&spelled_after, &src_after)
                        .is_some(),
                );
            }
        }

        // Class 3 — frontmatter rooted strings naming this root.
        if let Some(fm) = frontmatter_span(doc) {
            for occ in frontmatter_rooted(&doc.raw, fm, &self.spec.root_names) {
                let Some(new) = map_string_path(self.spec, &occ.path) else {
                    continue;
                };
                if frozen {
                    plan.immutable.push(Skip {
                        path: path.to_owned(),
                        line: line_of(&doc.raw, occ.slot.start),
                        kind: RefKind::Rooted,
                        old: occ.path.clone(),
                        new,
                    });
                } else {
                    file.links.push(Rewrite {
                        span: occ.slot.clone(),
                        text: new.clone(),
                        kind: RefKind::Rooted,
                        ambient: false,
                        minted_dest: None,
                        old: occ.path.clone(),
                        new,
                    });
                }
            }
        }

        // Class 4 — lock rows. An immutable prefix does not reach them
        // (`move.md` §6): the row's claim is `hash:` + `fingerprint:`, which
        // the move leaves intact, and `object:` is a pointer this engine mints
        // and owns — so it is repointed in a frozen file exactly as anywhere
        // else, the path slot and nothing more.
        match lock::find(doc) {
            Ok(Some(found)) => {
                let mut updated = found.lock.clone();
                let mut rows = Vec::new();
                for pin in &mut updated.pins {
                    let Some(new_object) = self.repoint_object(path, &pin.object) else {
                        continue;
                    };
                    rows.push((pin.object.clone(), new_object.clone()));
                    pin.object = new_object;
                }
                if !rows.is_empty() {
                    file.lock = Some(LockRewrite {
                        span: found.span.clone(),
                        text: lock::render(&updated),
                        rows,
                    });
                }
            }
            Ok(None) => {}
            Err(_) => plan.lock_unreadable.push(path.to_owned()),
        }

        if !file.links.is_empty() || file.lock.is_some() {
            plan.rewrites.push(file);
        }
    }

    fn names_this_root(&self, name: &addr::MountName) -> bool {
        self.spec.root_names.iter().any(|n| n == name.as_str())
    }

    /// Where `spelling` lands today, through the three-rule owner's order: a
    /// corpus key, a corpus key plus `.md`, then stage 1.
    fn resolve_now(&self, spelling: &str, from: &str) -> Option<String> {
        if self.docs.contains_key(spelling) {
            return Some(spelling.to_owned());
        }
        let with_md = format!("{spelling}.md");
        if self.docs.contains_key(&with_md) {
            return Some(with_md);
        }
        self.index.resolve_linkpath(spelling, from)
    }

    /// `src_after` is where the REFERRING file lands, which the caller owns:
    /// a corpus member's is read off the mapping, and a `.canvas` carrier's is
    /// the move applied to its path — a canvas is not in the mapping, so a
    /// moving canvas asked from its old path would have its bare links judged
    /// by the wrong directory.
    fn decide(&self, src: &str, src_after: &str, target: &str) -> Decision {
        if addr::head_carries_root_separator(target) {
            return self.decide_rooted(src, target);
        }
        // Interrupted-retry protection (`move.md` §9): when resuming an
        // interrupted move, never fall through to `index.resolve_linkpath` for
        // a link whose key was minted by this move for a moved destination —
        // even if a competing twin appeared between the interrupted run and the
        // retry.
        if let Some(decision) = self.decide_resuming_minted(src, src_after, target) {
            return decision;
        }
        let Some(pre) = self.index.resolve_linkpath(target, src) else {
            return Decision::Keep;
        };
        let moved_dest = self.mapping.get(&pre).cloned();
        let expected = mapped(self.mapping, &pre);
        let (key, has_md) = split_md(target);
        let expected_key = strip_md(&expected);
        let target_key = model::link_key(target);

        if key.contains('/') {
            let resolved_after = self.after.resolve_linkpath(target, src_after);
            if resolved_after.as_deref() == Some(expected.as_str()) {
                return Decision::Keep;
            }
            if target_key == model::link_key(&pre) {
                return self.checked_path_rewrite(
                    expected_key,
                    has_md,
                    &expected,
                    src_after,
                    moved_dest,
                );
            }
            let segments: Vec<&str> = expected_key.split('/').collect();
            for n in 2..=segments.len() {
                let suffix = segments[segments.len() - n..].join("/");
                if self.unique(&suffix, &expected) {
                    return Decision::Rewrite {
                        new: with_md(&suffix, has_md),
                        minted_dest: moved_dest,
                    };
                }
            }
            return self.checked_path_rewrite(
                expected_key,
                has_md,
                &expected,
                src_after,
                moved_dest,
            );
        }

        // A bare name (`move.md` §5).
        // A link written through a frontmatter alias (not the file's basename,
        // normalized through the same `model::link_key` / `model::basename_lc`
        // owner as `CorpusIndex::candidates`) stays untouched whenever the
        // post-move resolver still picks the moved page, and refuses under §5
        // if a twin takes over.
        let old_base_lc = model::basename_lc(&pre);
        let new_base = basename(expected_key);
        if target_key != old_base_lc {
            if self.after.resolve_linkpath(target, src_after).as_deref() == Some(expected.as_str())
            {
                return Decision::Keep;
            }
            return Decision::Ambiguous(self.after.linkpath_candidates(target));
        }
        // A basename the move changed is rewritten to the new name when that
        // name is unique — a rename onto a basename another page carries is the
        // ambiguity refusal. An unchanged basename keeps its bucket (a move
        // never adds a file to one), so the only thing the move can change is
        // the pick: an answer that flips to a twin refuses, never a silent
        // retarget.
        if old_base_lc != model::basename_lc(&expected) {
            let candidates = self.after.linkpath_candidates(new_base);
            if candidates.as_slice() == [expected.clone()] {
                return Decision::Rewrite {
                    new: with_md(new_base, has_md),
                    minted_dest: moved_dest,
                };
            }
            return Decision::Ambiguous(candidates);
        }
        if self.after.resolve_linkpath(target, src_after).as_deref() == Some(expected.as_str()) {
            return Decision::Keep;
        }
        Decision::Ambiguous(self.after.linkpath_candidates(target))
    }

    /// Decide a link in an admitted resuming file whose key was minted by this
    /// move (`move.md` §9). Keep iff it still resolves cleanly to
    /// `recorded_dest`; otherwise upgrade to a longer unique suffix / full path
    /// (path-bearing) or refuse `Ambiguous` (bare), never falling through to
    /// `index.resolve_linkpath`. Orthogonal `legacy_full_path` keeps pre-upgrade
    /// full-path NEW protection active alongside `minted`.
    fn decide_resuming_minted(&self, src: &str, src_after: &str, target: &str) -> Option<Decision> {
        let entry = self.spec.resuming_minted.get(src)?;
        let target_key = model::link_key(target);
        if let Some(recorded_dest) = entry.minted.get(&target_key)
            && self.destinations.contains(recorded_dest)
        {
            if minted_dest_still_clean(self.after, target, src_after, recorded_dest) {
                return Some(Decision::Keep);
            }
            let (key, has_md) = split_md(target);
            if key.contains('/') {
                let expected_key = strip_md(recorded_dest);
                if target_key == model::link_key(recorded_dest) {
                    return Some(self.checked_path_rewrite(
                        expected_key,
                        has_md,
                        recorded_dest,
                        src_after,
                        Some(recorded_dest.clone()),
                    ));
                }
                let segments: Vec<&str> = expected_key.split('/').collect();
                for n in 2..=segments.len() {
                    let suffix = segments[segments.len() - n..].join("/");
                    if self.unique(&suffix, recorded_dest) {
                        return Some(Decision::Rewrite {
                            new: with_md(&suffix, has_md),
                            minted_dest: Some(recorded_dest.clone()),
                        });
                    }
                }
                return Some(self.checked_path_rewrite(
                    expected_key,
                    has_md,
                    recorded_dest,
                    src_after,
                    Some(recorded_dest.clone()),
                ));
            }
            return Some(Decision::Ambiguous(self.after.linkpath_candidates(target)));
        }
        if entry.legacy_full_path
            && legacy_full_path_matches(self.after, self.destinations, target, src_after)
        {
            return Some(Decision::Keep);
        }
        None
    }

    /// Mint a full-path rewrite and verify it resolves to `expected` from
    /// `src_after`. When `expected_key` is a bare root-level name (no `/`),
    /// require uniqueness so the move never mints an ambiguous bare link that
    /// breaks crash-retry convergence (`move.md` §5, §9).
    fn checked_path_rewrite(
        &self,
        expected_key: &str,
        has_md: bool,
        expected: &str,
        src_after: &str,
        minted_dest: Option<String>,
    ) -> Decision {
        let candidate = with_md(expected_key, has_md);
        let ok = if expected_key.contains('/') {
            self.after
                .resolve_linkpath(&candidate, src_after)
                .as_deref()
                == Some(expected)
        } else {
            self.unique(&candidate, expected)
        };
        if ok {
            Decision::Rewrite {
                new: candidate,
                minted_dest,
            }
        } else {
            Decision::Ambiguous(self.after.linkpath_candidates(&candidate))
        }
    }

    fn decide_rooted(&self, src: &str, target: &str) -> Decision {
        let Ok(parsed) = addr::Addr::parse(target) else {
            return Decision::Keep;
        };
        let Some(root) = parsed.root() else {
            return Decision::Keep;
        };
        if !self.names_this_root(root) {
            return Decision::Keep;
        }
        let Some(colon) = target.find(':') else {
            return Decision::Keep;
        };
        let path = &target[colon + 1..];
        let Some(dest) = self.resolve_now(path, src) else {
            return Decision::Keep;
        };
        let Some(new_dest) = self.mapping.get(&dest) else {
            return Decision::Keep;
        };
        let (_, has_md) = split_md(path);
        let new = format!(
            "{}{}",
            &target[..=colon],
            with_md(strip_md(new_dest), has_md)
        );
        if new == target.trim() {
            return Decision::Keep;
        }
        Decision::Rewrite {
            new,
            minted_dest: None,
        }
    }

    /// Is `spelling`'s post-move candidate set exactly `expected`?
    fn unique(&self, spelling: &str, expected: &str) -> bool {
        let candidates = self.after.linkpath_candidates(spelling);
        candidates.len() == 1 && candidates[0] == expected
    }

    /// The full-path form a reference would take after the move — the advisory
    /// spelling an immutable skip reports for a bare name that would flip.
    fn full_form(&self, src: &str, target: &str) -> String {
        let (_, has_md) = split_md(target);
        match self.index.resolve_linkpath(target, src) {
            Some(pre) => with_md(strip_md(&mapped(self.mapping, &pre)), has_md),
            None => target.to_owned(),
        }
    }

    /// A lock row's new `object:`, or `None` when the row names no moved page.
    fn repoint_object(&self, src: &str, object: &str) -> Option<String> {
        let (prefix, path) = if addr::head_carries_root_separator(object) {
            let parsed = addr::Addr::parse(object).ok()?;
            if !self.names_this_root(parsed.root()?) {
                return None;
            }
            let colon = object.find(':')?;
            (&object[..=colon], &object[colon + 1..])
        } else {
            ("", object)
        };
        let dest = self.resolve_now(path, src)?;
        let new_dest = self.mapping.get(&dest)?;
        let new_object = format!("{prefix}{}", strip_md(new_dest));
        if new_object == object {
            return None;
        }
        Some(new_object)
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// Every corpus member that moves: `old → new` for a file, `old/… → new/…`
/// for a directory.
fn mapping_of(docs: &Docs, spec: &MoveSpec) -> BTreeMap<String, String> {
    let mut mapping = BTreeMap::new();
    if spec.is_dir {
        let prefix = format!("{}/", spec.old);
        for path in docs.keys() {
            if let Some(rest) = path.strip_prefix(&prefix) {
                mapping.insert(path.clone(), format!("{}/{rest}", spec.new));
            }
        }
    } else if docs.contains_key(&spec.old) {
        mapping.insert(spec.old.clone(), spec.new.clone());
    }
    mapping
}

fn mapped(mapping: &BTreeMap<String, String>, path: &str) -> String {
    mapping
        .get(path)
        .cloned()
        .unwrap_or_else(|| path.to_owned())
}

/// A plain path string (a rooted string's path half) mapped across the move:
/// the directory prefix or the file itself, with or without `.md`. `None`
/// when it names nothing under OLD.
fn map_string_path(spec: &MoveSpec, path: &str) -> Option<String> {
    if spec.is_dir {
        if path == spec.old {
            return Some(spec.new.clone());
        }
        if let Some(rest) = path.strip_prefix(&format!("{}/", spec.old)) {
            return Some(format!("{}/{rest}", spec.new));
        }
        return None;
    }
    if path == spec.old {
        return Some(spec.new.clone());
    }
    let (key, has_md) = split_md(path);
    if !has_md && format!("{key}.md") == spec.old {
        return Some(strip_md(&spec.new).to_owned());
    }
    None
}

/// `(spelling without one trailing .md, whether it carried one)`.
/// Trims surrounding whitespace first so spaced links such as
/// `[[old.md | label]]` preserve their `.md` extension (matching
/// [`model::link_key`]).
fn split_md(spelling: &str) -> (&str, bool) {
    let trimmed = spelling.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[bytes.len() - 3..].eq_ignore_ascii_case(b".md") {
        (&trimmed[..trimmed.len() - 3], true)
    } else {
        (trimmed, false)
    }
}

fn strip_md(path: &str) -> &str {
    split_md(path).0
}

fn with_md(spelling: &str, has_md: bool) -> String {
    if has_md {
        format!("{spelling}.md")
    } else {
        spelling.to_owned()
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn line_of(raw: &str, offset: usize) -> usize {
    let mut end = offset.min(raw.len());
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].matches('\n').count() + 1
}

// ---------------------------------------------------------------------------
// Occurrences — where a reference's target slot sits in the page bytes
// ---------------------------------------------------------------------------

struct Occ {
    /// The target slot: the bytes after the opening `[[`, up to the fragment,
    /// the alias, or the closing `]]`.
    slot: ByteSpan,
    target: String,
    kind: RefKind,
}

/// Every wikilink and embed the parse yields, plus every `[[…]]` inside the
/// frontmatter block, slot order.
fn occurrences(doc: &Document) -> Vec<Occ> {
    let mut out = Vec::new();
    body_links(&doc.root, &doc.raw, &mut out);
    // The one frontmatter scanner (`model::frontmatter_wikilinks`): every link
    // this door rewrites under a key is a row of the `frontmatter_link` relation.
    out.extend(
        model::frontmatter_wikilinks(doc)
            .into_iter()
            .map(|link| Occ {
                slot: link.slot,
                target: link.target,
                kind: RefKind::Frontmatter,
            }),
    );
    out.sort_by_key(|o| o.slot.start);
    out
}

fn body_links(node: &Node, raw: &str, out: &mut Vec<Occ>) {
    match &node.kind {
        NodeKind::Wikilink { target, .. } => {
            push_slot(raw, &node.span, target, RefKind::Wikilink, out);
        }
        NodeKind::Embed { target, .. } => push_slot(raw, &node.span, target, RefKind::Embed, out),
        _ => {}
    }
    for child in &node.children {
        body_links(child, raw, out);
    }
}

/// The slot is located structurally — the first `[[` inside the node's own
/// span — and verified to carry the parsed target byte for byte; a node whose
/// bytes do not (a parse the lexer normalized) is left alone rather than
/// rewritten at a guessed offset.
fn push_slot(raw: &str, span: &ByteSpan, target: &str, kind: RefKind, out: &mut Vec<Occ>) {
    let Some(head) = raw.get(span.clone()) else {
        return;
    };
    let Some(open) = head.find("[[") else {
        return;
    };
    let start = span.start + open + 2;
    if raw.get(start..start + target.len()) == Some(target) {
        out.push(Occ {
            slot: start..start + target.len(),
            target: target.to_owned(),
            kind,
        });
    }
}

fn frontmatter_span(doc: &Document) -> Option<ByteSpan> {
    doc.root
        .children
        .iter()
        .find(|c| matches!(c.kind, NodeKind::Frontmatter { .. }))
        .map(|n| n.span.clone())
}

struct RootedOcc {
    /// The path half of the token, after the `root:` head and before any `#`.
    slot: ByteSpan,
    path: String,
}

/// A value-token boundary inside frontmatter: whitespace, a quote, a bracket,
/// a comma, or a backtick.
fn is_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '[' | ']' | ',' | '`')
}

/// Plain `root:path` tokens inside the frontmatter block whose root names
/// this root — a value token bounded by [`is_delim`], parsed through the one
/// address constructor. A token inside a `[[…]]` is a frontmatter wikilink,
/// owned by `model::frontmatter_wikilinks`.
fn frontmatter_rooted(raw: &str, fm: ByteSpan, root_names: &[String]) -> Vec<RootedOcc> {
    let mut out = Vec::new();
    let Some(text) = raw.get(fm.clone()) else {
        return out;
    };
    let mut at = 0;
    while at < text.len() {
        let Some(first) = text[at..].find(|c: char| !is_delim(c)) else {
            break;
        };
        let start = at + first;
        let len = text[start..].find(is_delim).unwrap_or(text.len() - start);
        let token = &text[start..start + len];
        at = start + len;
        if text[..start].ends_with("[[") || !addr::head_carries_root_separator(token) {
            continue;
        }
        let Some(colon) = token.find(':') else {
            continue;
        };
        let Ok(parsed) = addr::Addr::parse(token) else {
            continue;
        };
        let Some(root) = parsed.root() else {
            continue;
        };
        if !root_names.iter().any(|n| n == root.as_str()) {
            continue;
        }
        // The path slot is what `addr` parsed, located in the token verbatim —
        // the grammar owns the split (`address-grammar.md` §4.1).
        let end = colon + 1 + parsed.path().len();
        if parsed.path().is_empty() || token.get(colon + 1..end) != Some(parsed.path()) {
            continue;
        }
        out.push(RootedOcc {
            slot: fm.start + start + colon + 1..fm.start + start + end,
            path: token[colon + 1..end].to_owned(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(raw: &str) -> std::sync::Arc<Document> {
        std::sync::Arc::new(model::build(raw.to_owned(), syntax::parse(raw)))
    }

    fn corpus(pages: &[(&str, &str)]) -> (CorpusIndex, Docs) {
        let mut docs = Docs::new();
        let mut index = CorpusIndex::new();
        for (path, raw) in pages {
            let d = doc(raw);
            index.insert(path, &d);
            docs.insert((*path).to_owned(), d);
        }
        (index, docs)
    }

    fn spec(old: &str, new: &str, is_dir: bool) -> MoveSpec {
        MoveSpec {
            old: old.to_owned(),
            new: new.to_owned(),
            is_dir,
            immutable: Vec::new(),
            root_names: vec!["wiki".to_owned()],
            resuming_minted: BTreeMap::new(),
        }
    }

    /// A plan over a corpus with no canvas carrier — every gate about the four
    /// markdown classes.
    fn plan_md(index: &CorpusIndex, docs: &Docs, spec: &MoveSpec) -> MovePlan {
        plan(index, docs, &Canvases::new(), spec)
    }

    fn canvases(files: &[(&str, &str)]) -> Canvases {
        files
            .iter()
            .map(|(path, raw)| ((*path).to_owned(), raw.as_bytes().to_vec()))
            .collect()
    }

    /// A canvas travels with the directory it sits in, so its bare links are
    /// judged from the directory it will sit in — not the one it left. Here
    /// `[[x]]` keeps naming the twin in its own folder across the move; asked
    /// from the canvas's OLD path the resolver's tie-break would fall to the
    /// shorter `x.md` at the root and the whole move would refuse as ambiguous.
    #[test]
    fn a_moving_canvas_is_asked_from_the_directory_it_lands_in() {
        let (index, docs) = corpus(&[("a/x.md", "# X\n"), ("x.md", "# Root X\n")]);
        let carriers = canvases(&[(
            "a/atlas.canvas",
            "{\"nodes\":[{\"type\":\"text\",\"text\":\"see [[x]]\"}]}",
        )]);
        let plan = plan(&index, &docs, &carriers, &spec("a", "b", true));
        assert!(
            plan.ambiguous.is_empty(),
            "the link still names the twin beside it: {plan:#?}"
        );
        assert!(plan.canvases.is_empty(), "nothing to rewrite: {plan:#?}");
        assert_eq!(plan.before, plan.after);
        assert_eq!(plan.after.dangling, 0);
    }

    fn rewrites_of<'a>(plan: &'a MovePlan, path: &str) -> &'a FileRewrite {
        plan.rewrites
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("{path} is rewritten: {plan:#?}"))
    }

    /// [`Prepared::refresh`] against its law: whenever it answers, the plan's
    /// rewrites with the touched pages' replaced are the rewrites a plan made
    /// over the changed corpus has. Small name pools make basename, alias and
    /// qualified-path collisions common.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_refreshed_plan_is_the_plan_made_again() {
        const PATHS: [&str; 10] = [
            "a/x.md", "a/y.md", "a/s/x.md", "b/x.md", "b/z.md", "x.md", "c/w.md", "c/n.md",
            "d/a/x.md", "d/v.md",
        ];
        const LINKS: [&str; 10] = [
            "x", "y", "a/x", "n", "k", "w", "z", "s/x", "wiki:a/x", "a/k",
        ];
        const ALIASES: [&str; 7] = ["k", "n", "a/k", "x", "q", "s/x", "d/m"];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut pick = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % 1_000_003).unwrap() % n
        };
        let page = |pick: &mut dyn FnMut(usize) -> usize| {
            let alias = if pick(4) == 0 {
                format!("aliases: [{}]\n", ALIASES[pick(ALIASES.len())])
            } else {
                String::new()
            };
            let rooted = if pick(4) == 0 {
                format!("source: \"wiki:{}\"\n", PATHS[pick(PATHS.len())])
            } else {
                String::new()
            };
            let pin = if pick(5) == 0 {
                let obj = LINKS[pick(LINKS.len())];
                let mut l = lock::Lock::new();
                l.upsert_pin(lock::PinEntry::new(
                    obj,
                    "9ae3f1deadbeef",
                    lock::Selector::Path(vec!["Top".to_owned()]),
                    "fp1.span2.b3.a8222f5a",
                ));
                format!("\n{}\n", lock::render(&l))
            } else {
                String::new()
            };
            let (one, two, three) = (pick(10), pick(10), pick(10));
            format!(
                "---\n{alias}{rooted}owner: \"[[{}]]\"\n---\n[[{}]] and [[{}]]\n{pin}",
                LINKS[one], LINKS[two], LINKS[three]
            )
        };
        let (mut kept, mut again, mut lock_repoints, mut frozen_lock_repoints) = (0, 0, 0, 0);
        for _ in 0..4000 {
            let mut was: BTreeMap<&str, String> = BTreeMap::new();
            for path in PATHS {
                if path == "a/x.md" || pick(3) > 0 {
                    was.insert(path, page(&mut pick));
                }
            }
            let mut now = was.clone();
            for _ in 0..=pick(2) {
                let path = PATHS[pick(PATHS.len())];
                if pick(3) == 0 {
                    now.remove(path);
                } else {
                    now.insert(path, page(&mut pick));
                }
            }
            let build = |pages: &BTreeMap<&str, String>| {
                let rows: Vec<(&str, &str)> = pages.iter().map(|(p, b)| (*p, b.as_str())).collect();
                corpus(&rows)
            };
            let (was_index, was_docs) = build(&was);
            let (now_index, now_docs) = build(&now);
            let touched: Vec<String> = PATHS
                .iter()
                .filter(|p| was.get(**p) != now.get(**p))
                .map(|p| (*p).to_owned())
                .collect();
            let mut spec = match pick(3) {
                0 => spec("a/x.md", "c/m.md", false),
                1 => spec("a/x.md", "e/x.md", false),
                _ => spec("a", "e", true),
            };
            if pick(3) == 0 {
                spec.immutable.push("d".to_owned());
            }
            let mut carriers = Canvases::new();
            if pick(2) == 0 {
                let link = LINKS[pick(LINKS.len())];
                let file_node = PATHS[pick(PATHS.len())];
                let canvas_path = if pick(2) == 0 {
                    "a/map.canvas"
                } else {
                    "d/map.canvas"
                };
                carriers.insert(
                    canvas_path.to_owned(),
                    format!(
                        "{{\"nodes\":[{{\"type\":\"file\",\"file\":\"{file_node}\"}},\
                         {{\"type\":\"text\",\"text\":\"see [[{link}]]\"}}]}}"
                    )
                    .into_bytes(),
                );
            }
            let mut prepared = prepare(&was_index, &was_docs, &carriers, &spec);
            assert!(
                prepared.plan.lock_unreadable.is_empty(),
                "generated lock blocks must parse cleanly: {:?}",
                prepared.plan.lock_unreadable
            );
            if !prepared.plan.ambiguous.is_empty() {
                continue;
            }
            let Some(pages) = prepared.refresh(&spec, &was_docs, &now_index, &now_docs, &touched)
            else {
                again += 1;
                continue;
            };
            kept += 1;
            let mut landing: BTreeMap<String, FileRewrite> = prepared
                .plan
                .rewrites
                .iter()
                .map(|f| (f.path.clone(), f.clone()))
                .collect();
            for (path, rewrite) in pages {
                landing.remove(&path);
                if let Some(file) = rewrite {
                    landing.insert(path, file);
                }
            }
            let fresh = plan(&now_index, &now_docs, &carriers, &spec);
            assert!(
                fresh.lock_unreadable.is_empty(),
                "fresh lock blocks must parse cleanly: {:?}",
                fresh.lock_unreadable
            );
            assert!(fresh.ambiguous.is_empty(), "{was:#?}\n{now:#?}\n{fresh:#?}");
            let landing_vec: Vec<FileRewrite> = landing.into_values().collect();
            for f in &landing_vec {
                if f.lock.is_some() {
                    lock_repoints += 1;
                    if spec.immutable.iter().any(|p| under_prefix(p, &f.path)) {
                        frozen_lock_repoints += 1;
                    }
                }
            }
            assert_eq!(landing_vec, fresh.rewrites, "{was:#?}\n{now:#?}");
            assert_eq!(
                prepared.plan.canvases, fresh.canvases,
                "canvases diverged: {was:#?}\n{now:#?}"
            );
        }
        assert!(
            kept > 300 && again > 300 && lock_repoints > 0 && frozen_lock_repoints > 0,
            "all classes met: kept={kept} again={again} lock={lock_repoints} frozen_lock={frozen_lock_repoints}"
        );
    }

    /// Card Row 2 (`move.md` §9): when `resuming` an interrupted move that
    /// already rewrote `b/one.md` to `[[c/old]]`, re-running `a/old.md -> c/old.md`
    /// while `x/c/old.md` exists keeps `[[c/old]]` untouched instead of
    /// retargeting it to `[[x/c/old]]`. On a fresh move (`resuming: false`),
    /// a pre-existing `[[c/old]]` meant `x/c/old.md` and IS rewritten to
    /// `[[x/c/old]]` so fresh moves never silently retarget legitimate links.
    #[test]
    fn retry_keeps_link_already_rewritten_to_new_while_fresh_move_protects_twin() {
        let (index, docs) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("x/c/old.md", "# Unrelated\n"),
            ("b/one.md", "[[c/old]]\n"),
            ("b/two.md", "[[a/old]]\n"),
        ]);
        // Fresh move (`resuming: false`): `[[c/old]]` in `b/one.md` names
        // `x/c/old.md` and must be rewritten to `[[x/c/old]]`.
        let fresh = plan_md(&index, &docs, &spec("a/old.md", "c/old.md", false));
        assert!(fresh.ambiguous.is_empty(), "{fresh:#?}");
        let one_fresh = rewrites_of(&fresh, "b/one.md");
        assert_eq!(one_fresh.apply(&docs["b/one.md"].raw), "[[x/c/old]]\n");

        // Resuming an interrupted move with `b/one.md` recorded: `[[c/old]]` in
        // `b/one.md` was already rewritten by run 1 and stays `[[c/old]]`.
        let mut retry_spec = spec("a/old.md", "c/old.md", false);
        let mut minted = BTreeMap::new();
        minted.insert("c/old".to_owned(), "c/old.md".to_owned());
        retry_spec.resuming_minted.insert(
            "b/one.md".to_owned(),
            ResumingMinted {
                minted,
                legacy_full_path: false,
            },
        );
        let retry = plan_md(&index, &docs, &retry_spec);
        assert!(retry.ambiguous.is_empty(), "{retry:#?}");
        assert!(
            retry.rewrites.iter().all(|f| f.path != "b/one.md"),
            "b/one.md already names NEW and must not be retargeted on retry: {retry:#?}"
        );
        let two = rewrites_of(&retry, "b/two.md");
        assert_eq!(two.apply(&docs["b/two.md"].raw), "[[c/old]]\n");
        assert_eq!(retry.after.dangling, 0);
    }

    /// Card Row 11a + PR #631 P3 (`move.md` §5): when rewriting a full path
    /// (`[[a/old]]`) OR a partial-path fallback (`[[a/old]]` for `d/a/old.md`)
    /// in `x/c/ref.md` to `[[c/old]]` would resolve to sibling `x/c/old.md`
    /// instead of `c/old.md`, the plan refuses as ambiguous rather than
    /// silently retargeting.
    #[test]
    fn full_path_and_partial_fallback_refuse_ambiguous_when_sibling_wins() {
        // Full-path branch.
        let (index, docs) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("x/c/old.md", "# Sibling\n"),
            ("x/c/ref.md", "[[a/old]]\n"),
        ]);
        let p = plan_md(&index, &docs, &spec("a/old.md", "c/old.md", false));
        assert_eq!(p.ambiguous.len(), 1, "{p:#?}");
        assert_eq!(p.ambiguous[0].source, "x/c/ref.md");
        assert_eq!(p.ambiguous[0].linkpath, "a/old");
        assert_eq!(
            p.ambiguous[0].candidates,
            vec!["c/old.md".to_owned(), "x/c/old.md".to_owned()]
        );

        // Partial-path fallback branch (`d/a/old.md -> c/old.md`).
        let (index2, docs2) = corpus(&[
            ("d/a/old.md", "# Old\n"),
            ("x/c/old.md", "# Sibling\n"),
            ("x/c/ref.md", "[[a/old]]\n"),
        ]);
        let p2 = plan_md(&index2, &docs2, &spec("d/a/old.md", "c/old.md", false));
        assert_eq!(p2.ambiguous.len(), 1, "{p2:#?}");
        assert_eq!(p2.ambiguous[0].source, "x/c/ref.md");
        assert_eq!(p2.ambiguous[0].linkpath, "a/old");
        assert_eq!(
            p2.ambiguous[0].candidates,
            vec!["c/old.md".to_owned(), "x/c/old.md".to_owned()]
        );
    }

    /// PR #631 P2 (`move.md` §5, §9): moving `a/old.md` to root-level `new.md`
    /// while `x/new.md` exists refuses upfront as ambiguous instead of minting
    /// a bare `[[new]]` that breaks crash-retry convergence.
    #[test]
    fn root_level_new_with_nested_twin_refuses_ambiguous_upfront() {
        let (index, docs) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("x/new.md", "# Nested Twin\n"),
            ("b/one.md", "[[a/old]]\n"),
        ]);
        let p = plan_md(&index, &docs, &spec("a/old.md", "new.md", false));
        assert_eq!(p.ambiguous.len(), 1, "{p:#?}");
        assert_eq!(p.ambiguous[0].source, "b/one.md");
        assert_eq!(
            p.ambiguous[0].candidates,
            vec!["new.md".to_owned(), "x/new.md".to_owned()]
        );
    }

    /// Card Row 11b + PR #631 P1 (`move.md` §4/§5): a bare link written via a
    /// frontmatter alias stays untouched when the move renames the basename
    /// (refusing if a twin takes over), while bare basename links with spaces
    /// (`[[old | label]]`) or non-ASCII case (`[[ÜBER]]`) are still recognized
    /// as basename links via `model::link_key` and rewritten cleanly.
    #[test]
    fn bare_alias_kept_and_spaced_or_unicode_basename_links_rewritten() {
        let (index, docs) = corpus(&[
            ("a/old.md", "---\naliases: [k]\n---\n# Old\n"),
            ("other/fresh.md", "# Other Fresh\n"),
            ("b/ref.md", "[[k]]\n"),
        ]);
        let p = plan_md(&index, &docs, &spec("a/old.md", "c/fresh.md", false));
        assert!(p.ambiguous.is_empty(), "{p:#?}");
        assert!(p.rewrites.is_empty(), "alias link needs no rewrite: {p:#?}");
        assert_eq!(p.after.dangling, 0);

        // Shared alias whose sibling tie-break flips refuses as ambiguous.
        let (index2, docs2) = corpus(&[
            ("a/old.md", "---\naliases: [k]\n---\n# Old\n"),
            ("d/twin.md", "---\naliases: [k]\n---\n# Twin\n"),
            ("a/ref.md", "[[k]]\n"),
        ]);
        let p2 = plan_md(&index2, &docs2, &spec("a/old.md", "c/fresh.md", false));
        assert_eq!(p2.ambiguous.len(), 1, "{p2:#?}");
        assert_eq!(p2.ambiguous[0].source, "a/ref.md");
        assert_eq!(p2.ambiguous[0].linkpath, "k");

        // Spaced basename link `[[old | label]]` and non-ASCII uppercase
        // `[[ÜBER]]` must be rewritten, never misclassified as aliases.
        let (index3, docs3) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("a/über.md", "# Über\n"),
            ("b/ref.md", "[[old | label]] and [[ old ]] and [[ÜBER]]\n"),
        ]);
        let p3 = plan_md(&index3, &docs3, &spec("a/old.md", "c/fresh.md", false));
        assert!(p3.ambiguous.is_empty(), "{p3:#?}");
        let r3 = rewrites_of(&p3, "b/ref.md").apply(&docs3["b/ref.md"].raw);
        assert_eq!(r3, "[[fresh| label]] and [[fresh]] and [[ÜBER]]\n");

        let p4 = plan_md(&index3, &docs3, &spec("a/über.md", "c/neu.md", false));
        assert!(p4.ambiguous.is_empty(), "{p4:#?}");
        let r4 = rewrites_of(&p4, "b/ref.md").apply(&docs3["b/ref.md"].raw);
        assert_eq!(r4, "[[old | label]] and [[ old ]] and [[neu]]\n");
    }

    /// Older P1 (`Prepared::refresh` slash-alias trailing segment): when a
    /// concurrent writer adds or removes a slash-containing alias (`d/m`)
    /// whose last segment matches a move destination's basename (`e/d/m.md`),
    /// `Prepared::refresh` must return `None` to trigger a full replan.
    #[test]
    fn refresh_invalidates_when_slash_alias_matches_destination_basename() {
        let (was_index, was_docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("u/ref.md", "[[d/m]]\n"),
            ("z/other.md", "# Other\n"),
        ]);
        let (now_index, now_docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("u/ref.md", "[[d/m]]\n"),
            ("z/other.md", "---\naliases: [d/m]\n---\n# Other\n"),
        ]);
        let s = spec("a/x.md", "e/d/m.md", false);
        let none = Canvases::new();
        let mut prepared = prepare(&was_index, &was_docs, &none, &s);
        assert!(
            prepared.plan.ambiguous.is_empty(),
            "{:?}",
            prepared.plan.ambiguous
        );
        let refreshed = prepared.refresh(
            &s,
            &was_docs,
            &now_index,
            &now_docs,
            &["z/other.md".to_owned()],
        );
        assert!(
            refreshed.is_none(),
            "slash-alias d/m matching destination basename m must invalidate refresh"
        );
    }

    /// Concurrent `meridian/domain.md` edits that add, change, or remove
    /// `secondary:` change stage-1 resolution across the whole corpus, so
    /// `Prepared::refresh` must return `None` to force a full replan.
    #[test]
    fn refresh_invalidates_when_domain_secondary_prefixes_change() {
        let none = Canvases::new();
        let s = spec("live/a1b2c3d4/a1b2c3d4.md", "moved/x1.md", false);

        // Case 1: existing `meridian/domain.md` edited to declare `secondary: ["past/"]`.
        let (was_index, was_docs) = corpus(&[
            ("live/a1b2c3d4/a1b2c3d4.md", "# Live\n"),
            ("past/a1/a1b2c3d4/a1b2c3d4.md", "# Past\n"),
            ("past/a1/a1b2c3d4/note.md", "See [[a1b2c3d4]].\n"),
            ("meridian/domain.md", "---\nversion: 2\n---\n# Domain\n"),
        ]);
        let (now_index, now_docs) = corpus(&[
            ("live/a1b2c3d4/a1b2c3d4.md", "# Live\n"),
            ("past/a1/a1b2c3d4/a1b2c3d4.md", "# Past\n"),
            ("past/a1/a1b2c3d4/note.md", "See [[a1b2c3d4]].\n"),
            (
                "meridian/domain.md",
                "---\nversion: 2\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
            ),
        ]);
        let mut prepared = prepare(&was_index, &was_docs, &none, &s);
        assert!(
            prepared
                .refresh(
                    &s,
                    &was_docs,
                    &now_index,
                    &now_docs,
                    &[model::DOMAIN_CONFIG_PATH.to_owned()],
                )
                .is_none(),
            "editing meridian/domain.md secondary: must invalidate refresh"
        );

        // Case 2: `meridian/domain.md` newly added with `secondary: ["past/"]`.
        let (was_no_dom_idx, was_no_dom_docs) = corpus(&[
            ("live/a1b2c3d4/a1b2c3d4.md", "# Live\n"),
            ("past/a1/a1b2c3d4/a1b2c3d4.md", "# Past\n"),
            ("past/a1/a1b2c3d4/note.md", "See [[a1b2c3d4]].\n"),
        ]);
        let mut prepared_add = prepare(&was_no_dom_idx, &was_no_dom_docs, &none, &s);
        assert!(
            prepared_add
                .refresh(
                    &s,
                    &was_no_dom_docs,
                    &now_index,
                    &now_docs,
                    &[model::DOMAIN_CONFIG_PATH.to_owned()],
                )
                .is_none(),
            "adding meridian/domain.md with secondary: must invalidate refresh"
        );

        // Case 3: `meridian/domain.md` declaring `secondary: ["past/"]` removed.
        let mut prepared_rm = prepare(&now_index, &now_docs, &none, &s);
        assert!(
            prepared_rm
                .refresh(
                    &s,
                    &now_docs,
                    &was_no_dom_idx,
                    &was_no_dom_docs,
                    &[model::DOMAIN_CONFIG_PATH.to_owned()],
                )
                .is_none(),
            "removing meridian/domain.md with secondary: must invalidate refresh"
        );
    }

    /// A bare link whose basename does not change still resolves after the
    /// move and is byte-untouched; the plan is link-neutral.
    #[test]
    fn a_bare_link_to_a_relocated_page_is_untouched() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("notes/fan.md", "see [[x]] and [[x#Top|alias]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "b/x.md", false));
        assert!(plan.rewrites.is_empty(), "{plan:#?}");
        assert_eq!(
            plan.renames,
            vec![("a/x.md".to_owned(), "b/x.md".to_owned())]
        );
        assert_eq!(plan.before, plan.after);
        assert_eq!(plan.after.dangling, 0);
    }

    /// Renaming the basename rewrites bare links to the new name, keeping the
    /// fragment and alias bytes outside the slot and a `.md` the author wrote.
    #[test]
    fn a_basename_change_rewrites_bare_links_slot_only() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            (
                "notes/fan.md",
                "see [[x]] and ![[x#Top|alias]] and [[X.md]]\n",
            ),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "a/y.md", false));
        let file = rewrites_of(&plan, "notes/fan.md");
        let raw = &docs["notes/fan.md"].raw;
        assert_eq!(
            file.apply(raw),
            "see [[y]] and ![[y#Top|alias]] and [[y.md]]\n"
        );
        assert_eq!(file.count(RefKind::Wikilink), 2);
        assert_eq!(file.count(RefKind::Embed), 1);
        assert_eq!(plan.after.dangling, 0);
    }

    /// A link inside a markdown table cell escapes its alias pipe (`\|`, the
    /// form Obsidian mints there). It is one link like any other: the census
    /// counts it resolved on both sides, and the rewrite lands on the path
    /// slot alone — the escape byte and the alias are untouched.
    #[test]
    fn a_table_cell_link_is_rewritten_before_its_escaped_pipe() {
        let (index, docs) = corpus(&[
            ("browsers/parsez/PARSEZ.md", "# PARSEZ\n"),
            (
                "tools/index.md",
                "| tool | note |\n|---|---|\n| [[browsers/parsez/PARSEZ\\|parsez]] | cell |\n",
            ),
        ]);
        let plan = plan_md(
            &index,
            &docs,
            &spec("browsers/parsez", "tools/parsez", true),
        );
        let file = rewrites_of(&plan, "tools/index.md");
        assert_eq!(
            file.apply(&docs["tools/index.md"].raw),
            "| tool | note |\n|---|---|\n| [[tools/parsez/PARSEZ\\|parsez]] | cell |\n"
        );
        assert_eq!(file.count(RefKind::Wikilink), 1);
        assert_eq!(
            (plan.before, plan.after),
            (
                LinkCensus {
                    resolved: 1,
                    dangling: 0
                },
                LinkCensus {
                    resolved: 1,
                    dangling: 0
                }
            ),
            "the escaped form is a link the census counts, never a dangler"
        );
    }

    /// A partial path becomes the shortest unique suffix; a full path stays
    /// full; a bare link stays bare; a partial path that still resolves is
    /// untouched.
    #[test]
    fn a_directory_move_rewrites_at_the_class_the_author_wrote() {
        let (index, docs) = corpus(&[
            ("domains/knowledge/duckdb/DUCKDB.md", "# DuckDB\n"),
            (
                "domains/knowledge/duckdb/tips.md",
                "# Tips\n\nback to [[DUCKDB]]\n",
            ),
            (
                "synthesis/db.md",
                "[[duckdb/tips]] · [[knowledge/duckdb/DUCKDB]] · [[domains/knowledge/duckdb/tips]] · [[tips]]\n",
            ),
        ]);
        let plan = plan_md(
            &index,
            &docs,
            &spec("domains/knowledge/duckdb", "domains/data/duckdb", true),
        );
        assert_eq!(plan.renames.len(), 2);
        let file = rewrites_of(&plan, "synthesis/db.md");
        assert_eq!(
            file.apply(&docs["synthesis/db.md"].raw),
            "[[duckdb/tips]] · [[duckdb/DUCKDB]] · [[domains/data/duckdb/tips]] · [[tips]]\n"
        );
        assert!(
            plan.rewrites
                .iter()
                .all(|f| f.path != "domains/knowledge/duckdb/tips.md"),
            "a bare link between two moved pages still resolves: {plan:#?}"
        );
        assert_eq!(plan.after.dangling, 0);
    }

    /// A partial path whose shortest suffix is taken by a twin takes the next
    /// longer one.
    #[test]
    fn a_partial_path_takes_the_shortest_suffix_that_is_unique() {
        let (index, docs) = corpus(&[
            ("domains/knowledge/duckdb/tips.md", "# Tips\n"),
            ("domains/legacy/duckdb/tips.md", "# Old tips\n"),
            ("synthesis/db.md", "[[knowledge/duckdb/tips]]\n"),
        ]);
        let plan = plan_md(
            &index,
            &docs,
            &spec("domains/knowledge/duckdb", "domains/data/duckdb", true),
        );
        let file = rewrites_of(&plan, "synthesis/db.md");
        assert_eq!(
            file.apply(&docs["synthesis/db.md"].raw),
            "[[data/duckdb/tips]]\n"
        );
    }

    /// A bare name the move would leave between two files of one basename
    /// refuses with the pair named, and nothing is planned for that page —
    /// even though the resolver's tie-break would have picked the moved file.
    #[test]
    fn a_basename_collision_is_the_ambiguity_refusal() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("b/y.md", "# Y\n"),
            ("notes/fan.md", "see [[x]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "a/y.md", false));
        assert_eq!(plan.ambiguous.len(), 1, "{plan:#?}");
        let amb = &plan.ambiguous[0];
        assert_eq!(amb.source, "notes/fan.md");
        assert_eq!(amb.linkpath, "x");
        assert_eq!(
            amb.candidates,
            vec!["a/y.md".to_owned(), "b/y.md".to_owned()]
        );
        assert_eq!(plan.rewrites, [] as [FileRewrite; 0]);
    }

    /// A move that flips a bare link's pick to the twin is the same refusal:
    /// the source's own directory decided the pick, and the page left it.
    #[test]
    fn a_move_that_flips_a_bare_pick_to_the_twin_refuses_too() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("far/x.md", "# Other X\n"),
            ("far/fan.md", "see [[x]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("far/x.md", "zz/x.md", false));
        assert_eq!(plan.ambiguous.len(), 1, "{plan:#?}");
        assert_eq!(plan.ambiguous[0].source, "far/fan.md");
        assert_eq!(
            plan.ambiguous[0].candidates,
            vec!["a/x.md".to_owned(), "zz/x.md".to_owned()]
        );
    }

    /// Moved beside a twin the tie-break still ranks below it, the bare link
    /// keeps its answer — a standing collision is not this door's finding.
    #[test]
    fn a_move_that_keeps_a_bare_pick_is_left_alone() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("far/x.md", "# Other X\n"),
            ("a/fan.md", "see [[x]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "b/x.md", false));
        assert!(plan.ambiguous.is_empty(), "{plan:#?}");
        assert!(plan.rewrites.is_empty(), "{plan:#?}");
    }

    /// A collision the move neither creates nor moves into is not this door's
    /// finding: the link keeps resolving where it did.
    #[test]
    fn a_standing_collision_elsewhere_is_left_alone() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("t/readme.md", "# R\n"),
            ("u/readme.md", "# R\n"),
            ("t/fan.md", "see [[readme]] and [[x]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "b/x.md", false));
        assert!(plan.ambiguous.is_empty(), "{plan:#?}");
        assert!(plan.rewrites.is_empty(), "{plan:#?}");
    }

    /// Frontmatter wikilinks — scalar and list — and a rooted string naming
    /// this root are rewritten; one naming another root is not.
    #[test]
    fn frontmatter_links_and_rooted_strings_are_rewritten() {
        let (index, docs) = corpus(&[
            ("people/zt.md", "# ZT\n"),
            (
                "notes/card.md",
                "---\nowner: \"[[zt]]\"\nseat: [[people/zt|ZT]]\nlist:\n  - \"[[zt#Bio]]\"\nsource: \"wiki:people/zt.md#Bio\"\nother: \"elsewhere:people/zt.md\"\n---\n# Card\n",
            ),
        ]);
        let plan = plan_md(
            &index,
            &docs,
            &spec("people/zt.md", "domains/people/zt-user.md", false),
        );
        let file = rewrites_of(&plan, "notes/card.md");
        assert_eq!(
            file.apply(&docs["notes/card.md"].raw),
            "---\nowner: \"[[zt-user]]\"\nseat: [[domains/people/zt-user|ZT]]\nlist:\n  - \"[[zt-user#Bio]]\"\nsource: \"wiki:domains/people/zt-user.md#Bio\"\nother: \"elsewhere:people/zt.md\"\n---\n# Card\n"
        );
        assert_eq!(file.count(RefKind::Frontmatter), 3);
        assert_eq!(file.count(RefKind::Rooted), 1);
    }

    /// A lock row's `object:` is repointed and nothing else in the row moves;
    /// a row naming another page stays.
    #[test]
    fn a_lock_object_row_is_repointed_and_the_rest_of_the_row_stays() {
        let mut lock = lock::Lock::new();
        lock.upsert_pin(lock::PinEntry::new(
            "a/x",
            "9ae3f1deadbeef",
            lock::Selector::Path(vec!["Top".to_owned()]),
            "fp1.span2.b3.a8222f5a",
        ));
        lock.upsert_pin(lock::PinEntry::new(
            "other",
            "0000000000000000",
            lock::Selector::Path(Vec::new()),
            "fp1.span2.b3.00000000",
        ));
        let pinner = format!("# Pinner\n\n{}\n", lock::render(&lock));
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n\n## Top\n"),
            ("other.md", "# Other\n"),
            ("notes/pinner.md", pinner.as_str()),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "b/z.md", false));
        let file = rewrites_of(&plan, "notes/pinner.md");
        let lock_edit = file.lock.as_ref().expect("the lock is re-rendered");
        assert_eq!(lock_edit.rows, vec![("a/x".to_owned(), "b/z".to_owned())]);
        let applied = file.apply(&docs["notes/pinner.md"].raw);
        assert!(applied.contains("object: \"[[b/z]]\""), "{applied}");
        assert!(applied.contains("hash: \"9ae3f1deadbeef\""), "{applied}");
        assert!(applied.contains("object: \"[[other]]\""), "{applied}");
        assert_eq!(plan.lock_rows_rewritten(), 1);
    }

    /// A file under an immutable prefix is never rewritten: its breaking
    /// references are reported with their line and both spellings.
    #[test]
    fn an_immutable_prefix_reports_instead_of_rewriting() {
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n"),
            ("sources/git/rec.md", "# Rec\n\nline three [[x]]\n"),
            ("notes/fan.md", "see [[x]]\n"),
        ]);
        let mut s = spec("a/x.md", "a/y.md", false);
        s.immutable = vec!["sources".to_owned()];
        let plan = plan_md(&index, &docs, &s);
        assert_eq!(plan.immutable.len(), 1, "{plan:#?}");
        let skip = &plan.immutable[0];
        assert_eq!(skip.path, "sources/git/rec.md");
        assert_eq!(skip.line, 3);
        assert_eq!(skip.kind, RefKind::Wikilink);
        assert_eq!((skip.old.as_str(), skip.new.as_str()), ("x", "y"));
        assert!(plan.rewrites.iter().all(|f| f.path == "notes/fan.md"));
        assert_eq!(
            plan.after.dangling, 1,
            "the frozen link is predicted to dangle"
        );
    }

    /// An immutable prefix freezes prose, not bookkeeping (`move.md` §6): the
    /// frozen page's wikilink is reported and left, its lock row is repointed
    /// in the same page, and the row's other keys do not move.
    #[test]
    fn an_immutable_prefix_freezes_the_prose_and_repoints_the_lock_row() {
        let mut lock = lock::Lock::new();
        lock.upsert_pin(lock::PinEntry::new(
            "a/x",
            "9ae3f1deadbeef",
            lock::Selector::Path(vec!["Top".to_owned()]),
            "fp1.span2.b3.a8222f5a",
        ));
        let frozen_page = format!("# Rec\n\nline three [[x]]\n\n{}\n", lock::render(&lock));
        let (index, docs) = corpus(&[
            ("a/x.md", "# X\n\n## Top\n"),
            ("sources/rec.md", frozen_page.as_str()),
        ]);
        let mut s = spec("a/x.md", "a/y.md", false);
        s.immutable = vec!["sources".to_owned()];
        let plan = plan_md(&index, &docs, &s);

        assert_eq!(plan.immutable.len(), 1, "{plan:#?}");
        let skip = &plan.immutable[0];
        assert_eq!(skip.kind, RefKind::Wikilink);
        assert_eq!((skip.old.as_str(), skip.new.as_str()), ("x", "y"));

        let file = rewrites_of(&plan, "sources/rec.md");
        assert!(
            file.links.is_empty(),
            "no prose slot is rewritten: {file:#?}"
        );
        assert_eq!(plan.lock_rows_rewritten(), 1);
        let applied = file.apply(&docs["sources/rec.md"].raw);
        assert_eq!(
            applied,
            frozen_page.replace("object: \"[[a/x]]\"", "object: \"[[a/y]]\""),
            "the object path moved and not one byte more"
        );
    }

    /// A dangling link is nothing to protect: untouched, counted dangling on
    /// both sides.
    #[test]
    fn a_dangling_link_is_left_alone() {
        let (index, docs) = corpus(&[("a/x.md", "# X\n"), ("notes/fan.md", "see [[ghost]]\n")]);
        let plan = plan_md(&index, &docs, &spec("a/x.md", "b/x.md", false));
        assert_eq!(plan.rewrites, [] as [FileRewrite; 0]);
        assert_eq!(plan.before.dangling, 1);
        assert_eq!(plan.after.dangling, 1);
    }

    /// Multibyte UTF-8 paths whose `len() - 3` falls inside a code point must
    /// never panic in `split_md` or during move planning.
    #[test]
    fn split_md_handles_multibyte_utf8_boundaries() {
        assert_eq!(split_md("中文a"), ("中文a", false));
        assert_eq!(split_md("路径/文档1"), ("路径/文档1", false));
        assert_eq!(split_md("乔乔输出记录 2"), ("乔乔输出记录 2", false));
        assert_eq!(split_md("目录/中"), ("目录/中", false));
        assert_eq!(split_md("a/中文.md"), ("a/中文", true));
        assert_eq!(split_md("a/中文.MD"), ("a/中文", true));
        assert_eq!(split_md("old.md "), ("old", true));
        assert_eq!(split_md(" old.MD "), ("old", true));
    }

    /// PR #631 R2 P3 (`query/relocate.rs:772`): a spaced `.md` link such as
    /// `[[old.md | label]]` must preserve its `.md` extension on rewrite.
    #[test]
    fn spaced_md_link_preserves_extension_on_rewrite() {
        let (index, docs) = corpus(&[
            ("a/old.md", "# Old\n"),
            ("b/ref.md", "See [[old.md | label]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("a/old.md", "a/fresh.md", false));
        let applied = rewrites_of(&plan, "b/ref.md").apply(&docs["b/ref.md"].raw);
        assert_eq!(applied, "See [[fresh.md| label]]\n");
    }

    #[test]
    fn moving_in_a_corpus_with_cjk_paths_does_not_panic() {
        let (index, docs) = corpus(&[
            ("qiao.md", "# 乔乔输出记录\n"),
            (
                "目录/中文a.md",
                "# 索引\n\n参见 [[qiao]]、[[qiao.md]]、[[乔乔输出记录 2]] 与 [[目录/中文a]]\n",
            ),
            ("目录/乔乔输出记录 2.md", "# 旧版\n\n参见 [[qiao]]\n"),
        ]);
        let plan = plan_md(&index, &docs, &spec("qiao.md", "meta/qiao.md", false));
        assert_eq!(plan.before.dangling, 0);
        assert_eq!(plan.after.dangling, 0);
        assert_eq!(
            plan.renames,
            vec![("qiao.md".to_owned(), "meta/qiao.md".to_owned())]
        );

        let moved_cjk = plan_md(
            &index,
            &docs,
            &spec("目录/中文a.md", "归档/中文a.md", false),
        );
        assert_eq!(moved_cjk.before.dangling, 0);
        assert_eq!(moved_cjk.after.dangling, 0);
        let applied = rewrites_of(&moved_cjk, "目录/中文a.md").apply(&docs["目录/中文a.md"].raw);
        assert!(applied.contains("[[归档/中文a]]"), "{applied}");
    }

    /// PR #665 R3 P1 #2 (`query/src/relocate.rs:482-484,:532-536`): on an
    /// upward move (`drafts/notes` -> `notes`), `decide_rooted` must return
    /// `Decision::Keep` when the mapped target equals the existing target, and
    /// `repoint_object` must return `None` when the mapped object equals the
    /// existing object — emitting no no-op rewrite and admitting outside-edited
    /// resuming files in `resolve_edited_resuming`.
    #[test]
    fn decide_rooted_and_repoint_object_suppress_noop_rewrites_on_upward_move() {
        let mut lock_after = lock::Lock::new();
        lock_after.upsert_pin(lock::PinEntry::new(
            "notes/foo",
            "9ae3f1deadbeef",
            lock::Selector::Path(vec!["Foo".to_owned()]),
            "fp1.span2.b3.a8222f5a",
        ));
        let pinner = format!(
            "[[wiki:notes/foo]]\n[[wiki:notes/foo | label]]\n[[notes/bar]]\n# note\n\n{}\n",
            lock::render(&lock_after)
        );
        let (index, docs) = corpus(&[
            ("drafts/notes/foo.md", "# Foo\n"),
            ("drafts/notes/bar.md", "# Bar\n"),
            ("x/notes/bar.md", "# Twin Bar\n"),
            ("b/one.md", pinner.as_str()),
        ]);
        let mut s = spec("drafts/notes", "notes", true);
        s.root_names = vec!["wiki".to_owned()];

        let edited = BTreeMap::from([(
            "b/one.md".to_owned(),
            ResumingMinted {
                minted: BTreeMap::from([("notes/bar".to_owned(), "notes/bar.md".to_owned())]),
                legacy_full_path: false,
            },
        )]);
        let admitted = resolve_edited_resuming(&index, &docs, &Canvases::new(), &s, &edited);
        assert!(
            admitted.contains("b/one.md"),
            "already-rewritten rooted link and lock row must not disqualify b/one.md: {admitted:?}"
        );

        s.resuming_minted = edited;
        let plan = plan_md(&index, &docs, &s);
        assert!(
            plan.rewrites.is_empty(),
            "already-rewritten rooted links and lock rows must emit no no-op rewrites: {:#?}",
            plan.rewrites
        );
    }
}
