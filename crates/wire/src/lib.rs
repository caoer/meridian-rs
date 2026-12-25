//! The frozen wire vocabulary: `path/span/node_rev/root` + address grammar
//! (`SecRef`/`HpathSeg`) + op/request/response/error types (serde-only, zero
//! I/O) — the only Go-visible surface.
//!
//! Owns everything that crosses the process boundary, exactly as the frozen
//! contract states it (`docs/wire-contract.md` is normative; this crate
//! transcribes it and never restates its rules). Never does framing,
//! transport, I/O, or business logic; dependencies are serde only, so any
//! client can consume it without dragging a runtime.
//!
//! `model`'s types carry no serde derives; only this crate's types serialize.
//! Bridge behavior lives in the `wire-map` projection seam and the
//! `wire-serve` serve choke-point (`docs/laws.md` Law 3).
//!
//! Contract laws the types alone cannot enforce:
//! - Server side (v2 §3.2): unknown request fields MUST be rejected with
//!   `bad_request` — serde's default ignores them, and `deny_unknown_fields`
//!   does not compose with `flatten`; dispatch owes a strict decode pass.
//! - Client side (v2 §3.2): tolerate unknown error codes, dispatching on the
//!   closed `recovery` class alone (v2 §8); ignore unknown open-kind strings.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// v2 §1 wire vocabulary — the nouns
// ---------------------------------------------------------------------------

/// Workspace-relative file path (v2 §1): forward slashes, UTF-8, no leading
/// `/`, no `.`/`..` segments. Violations are the server's `bad_path`, not a client
/// panic — this newtype does not validate, it names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Path(pub String);

/// Half-open byte range `[start, end)` into raw on-disk bytes (v2 §1 span
/// sub-laws). UTF-8 bytes, never chars, never UTF-16. Serializes as the
/// two-element array `[start, end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span(pub u64, pub u64);

/// Opaque node content hash (v2 §1): 16 lowercase hex =
/// `blake3-256(full span bytes)[:16]`. Compare for equality only — never
/// parse, never order. `file_rev` is the same family and width over whole-file
/// bytes; both ride in this newtype.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeRev(pub String);

/// The `expected` a CREATE-door CAS refusal carries: the [`NodeRev`] of the
/// EMPTY DOCUMENT — `blake3-256("")[:16]`, because an absent file is bytewise
/// nothing. Not a nil hash, not the empty string, not a `b3:`-prefixed corpus
/// token.
///
/// Published here because `wire` is the only Go-visible surface and the daemon
/// needs the same token to tell "the path is occupied" from every other
/// `cas_mismatch` (the drift/remove-CAS and the splice verdict spell the same
/// code with a real rev in `expected`). [`ErrorBody::is_path_occupied`] is the
/// comparison; nobody should re-spell it.
///
/// The engine still COMPUTES its `absent_rev()` from the model rather than
/// reading this constant, and `wire_serve::write` carries the test that the two
/// agree — so a domain-rule change that moves the empty-document rev fails the
/// build loudly instead of leaving this constant quietly lying.
pub const ABSENT_REV: &str = "af1349b9f5f9a1a6";

/// Opaque Merkle root cursor: `"b3:" + 64 hex`, full width, never truncated
/// (v2 §1). Algorithm+domain prefixed; the prefix bumps on domain-rule change
/// (v2 §12.3). Equality comparison only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Root(pub String);

/// Client-chosen correlation token: a JSON integer in `[0, 2^53)` (v2 §3.1).
/// `u64` here; the raw-lexeme B2 law is the transport seam's to enforce.
pub type RequestId = u64;

// ---------------------------------------------------------------------------
// v2 §2.1 the mint address grammar (the ONE fleet grammar)
// ---------------------------------------------------------------------------

/// One hpath segment: raw heading text `h` + optional 1-based occurrence
/// index `n` (document order among identical raw texts at that position —
/// v2 §2.1). Per-segment byte-equality against the real containment tree.
///
/// The object form `{"h":…}` / `{"h":…,"n":…}` is the ONLY form, both
/// directions (v2 §2.1); the v1 bare string is refused loud. This refusal
/// text is single-sourced and shared by every door that can meet it (this
/// type's `Deserialize`, `wire-serve`'s decode); each door appends the
/// offending value.
pub const HPATH_SEG_V1_REFUSAL: &str =
    "hpath segment must be the object form `{h, n?}`; the v1 bare string is refused (v2 §2.1)";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct HpathSeg {
    /// Raw heading text. Shared, not owned: an address a door derives from a
    /// parsed tree takes the tree's own heading text by reference, so a long
    /// heading over many sections is stored once however many addresses
    /// carry it (merkle-spec §6.4). Serialized as the plain string.
    pub h: Arc<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
}

impl<'de> Deserialize<'de> for HpathSeg {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // The string arm survives only to name the refusal — without it a
        // retired v1 spelling gets serde's generic "invalid type".
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            Seg {
                h: String,
                #[serde(default)]
                n: Option<u32>,
            },
        }
        match Repr::deserialize(deserializer)? {
            Repr::Str(h) => Err(serde::de::Error::custom(format!(
                "{HPATH_SEG_V1_REFUSAL}: `{h}`"
            ))),
            Repr::Seg { h, n } => Ok(HpathSeg { h: h.into(), n }),
        }
    }
}

/// A strict mint-plane section ref — the three §2.1 forms, and no other
/// grammar on any ref-carrying wire surface (`cat`/`splice` targets and the
/// echoes in `toc` rows, receipts, deltas, verdicts). Stale names fail loud
/// (`ref_not_found`); duplicates refuse loud (`ambiguous_ref`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecRef {
    /// `{"hpath":[{"h":"Goals"},{"h":"Q3"}]}` — per-segment byte-equality.
    Hpath { hpath: Vec<HpathSeg> },
    /// `{"anchor":"r-000042"}` — block id, exact match, charset
    /// `[A-Za-z0-9-]+` on both planes (v2 §2.4, decision 011).
    Anchor { anchor: String },
    /// `{"fm_key":"title"}` — top-level frontmatter key; the node is the full
    /// key line (frontmatter plane is nodes, never ref grammar).
    FmKey { fm_key: String },
}

/// The composed-read section selector — the read face's addressing grammar,
/// tagged, with one arm per plane.
///
/// The heading arm carries segments — the same §2.1 grammar `put` takes in
/// `target.hpath` and [`ReadRow::hpath`] publishes — so a read-then-write loop
/// closes with no join, no split, and no projection to invert. The dewey and
/// anchor arms carry opaque ids, which are not addresses.
///
/// Conversion from a human string happens once, at an ingress door, through
/// [`ReadSel::parse`] — never inward of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReadSel {
    /// `{"hpath":[{"h":"Goals"},{"h":"Q3"}]}` — the heading plane, per-segment
    /// byte-equality on RAW heading text. A segment's `n` pins the occurrence
    /// among same-text siblings; absent, a unique match resolves and matching
    /// more than one node refuses `ambiguous_ref` naming the candidates
    /// (wire-contract A.3 — the strict plane never silently picks).
    Hpath { hpath: Vec<HpathSeg> },
    /// `{"n":"1.2.1"}` — the dewey ordinal the read face mints per heading
    /// row. Positional and NOT round-trippable across an edit; it addresses a
    /// row of a table the caller is holding, never a document address.
    Dewey { n: String },
    /// `{"anchor":"r-000042"}` — the `^id` block plane, id WITHOUT the `^`
    /// marker (charset `[A-Za-z0-9-]+`, v2 §2.4).
    Anchor { anchor: String },
}

impl ReadSel {
    /// The one human-string→selector door: a CLI `--section`, a `#Fragment`
    /// on a ref, a `pin` spec. Three disjoint spellings, decided in order:
    ///
    /// - `^id` → [`ReadSel::Anchor`].
    /// - digits and dots only (`1`, `1.2.1`) → [`ReadSel::Dewey`].
    /// - anything else → [`ReadSel::Hpath`], `/`-split into raw heading texts.
    ///
    /// The order is the disambiguation: a heading literally named `1.2` is
    /// unaddressable from a human string here, and the structured arm is what
    /// a caller meaning the heading uses.
    ///
    /// Heading text is taken verbatim — no sanitize, no `#n` sub-grammar, since
    /// `#` inside a human string is itself a live ingress delimiter (wikilinks,
    /// `path#frag`), so the occurrence index rides the structured form only.
    #[must_use]
    pub fn parse(s: &str) -> Self {
        if let Some(id) = s.strip_prefix('^') {
            return ReadSel::Anchor {
                anchor: id.to_owned(),
            };
        }
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return ReadSel::Dewey { n: s.to_owned() };
        }
        ReadSel::Hpath {
            hpath: s
                .split('/')
                .map(|h| HpathSeg {
                    h: h.into(),
                    n: None,
                })
                .collect(),
        }
    }

    /// The caller's own spelling, for a refusal message to name back. Display
    /// only — nothing addresses anything with this string, and no door parses
    /// it back.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            ReadSel::Hpath { hpath } => hpath
                .iter()
                .map(|s| match s.n {
                    Some(n) => format!("{}#{n}", s.h),
                    None => s.h.to_string(),
                })
                .collect::<Vec<_>>()
                .join("/"),
            ReadSel::Dewey { n } => n.clone(),
            ReadSel::Anchor { anchor } => format!("^{anchor}"),
        }
    }
}

// ---------------------------------------------------------------------------
// v2 §9 actor and now — wire inputs, never ambient
// ---------------------------------------------------------------------------

/// The §9 `now` format law, transcribed: RFC 3339 date-time —
/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` — format-validated, never generated
/// (the engine reads no wall clock; a malformed `now` is the server's
/// `bad_request`). Pure predicate, zero dependencies; the dispatch
/// strict-decode pass is its caller.
#[must_use]
pub fn now_is_rfc3339(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let num = |r: std::ops::Range<usize>| -> u32 {
        b[r].iter().fold(0, |a, d| a * 10 + u32::from(d - b'0'))
    };
    // date-time head: YYYY-MM-DDTHH:MM:SS (T or t per RFC 3339)
    if b.len() < 20
        || !digits(0..4)
        || b[4] != b'-'
        || !digits(5..7)
        || b[7] != b'-'
        || !digits(8..10)
        || !(b[10] == b'T' || b[10] == b't')
        || !digits(11..13)
        || b[13] != b':'
        || !digits(14..16)
        || b[16] != b':'
        || !digits(17..19)
    {
        return false;
    }
    let (year, month, day) = (num(0..4), num(5..7), num(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_len = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    // sec 60 admitted: RFC 3339 leap second
    if day == 0 || day > month_len || num(11..13) > 23 || num(14..16) > 59 || num(17..19) > 60 {
        return false;
    }
    // optional fraction: '.' 1*DIGIT
    let mut i = 19;
    if b[i] == b'.' {
        let frac_start = i + 1;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    // offset: Z/z or ±HH:MM
    match b.get(i) {
        Some(b'Z' | b'z') => i + 1 == b.len(),
        Some(b'+' | b'-') => {
            i + 6 == b.len()
                && digits(i + 1..i + 3)
                && b[i + 3] == b':'
                && digits(i + 4..i + 6)
                && num(i + 1..i + 3) <= 23
                && num(i + 4..i + 6) <= 59
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// v2 §4.4 the write grammar (batch splice)
// ---------------------------------------------------------------------------

/// One batch edit (v2 §4.4): a §2.1 target + one of exactly two edit shapes +
/// the optional node-grain CAS guard. All targets and guards resolve against
/// the PRE-batch state; the edits' replaced regions must be pairwise disjoint
/// (`bad_request{overlap}` — §4.4 region grain).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    pub target: SecRef,
    pub edit: EditShape,
    /// Node-grain guard (§5.1): compared against blake3 of the target's full
    /// span bytes re-derived at execution time — mismatch is `cas_mismatch`
    /// → refresh one thing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_node_rev: Option<NodeRev>,
}

/// Exactly three edit shapes (§4.4) — externally tagged on the wire
/// (`{"match":{…}}` / `{"put":{…}}` / `{"remove":{}}`).
///
/// `Match` and `Put` are VALUE/CONTENT shapes — they say what bytes a node
/// carries. [`EditShape::Remove`] is the one IDENTITY shape — it says the node
/// is not there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditShape {
    /// Edit-exact: `old` must occur exactly once in the target's full span
    /// bytes; zero → `no_match`, two+ → `not_unique{matches}`. No regex, no
    /// fuzz; matched SERVER-side.
    Match { old: String, new: String },
    /// Whole-slot write at a [`PutAt`] position.
    Put { at: PutAt, text: String },
    /// Strike a frontmatter key out of the block, moving it to R4's ABSENT
    /// state (§ A.6.6). **`SecRef::FmKey` targets only** — a `hpath` or
    /// `anchor` target refuses `bad_request`, because a section and an anchor
    /// already retire through the parent's content slot (§4.4
    /// `target_identity`) and a second spelling of that is what this contract
    /// forbids. The frontmatter plane is the one plane that doctrine cannot
    /// reach: §2.1's grammar cannot name the `---` block, so a `fm_key` leaf
    /// has no addressable parent.
    ///
    /// No fields, and no `text` in particular: this shape writes no VALUE, so
    /// the § A.6.3a encoder does not own it. The replaced region is the key's
    /// grain span PLUS its line terminator — the one shape whose region is
    /// wider than its target's span, because §1 excludes the terminator from a
    /// leaf's span and leaving it behind would leave a blank line where the
    /// key was.
    ///
    /// An absent key refuses `ref_not_found`: removal is NOT idempotent, so a
    /// typo'd key and a finished job never return the same frame (§ A.6.6).
    Remove {},
}

/// The four put positions (§4.4). `All`/`Content`/`End` are the general
/// whole-slot writes; `Upsert` is the `fm_key`-only property set door.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PutAt {
    /// Replace the full span, heading included.
    All,
    /// Replace the content span, heading preserved.
    Content,
    /// Insert `text` at the span-end byte — the append verb. Raw byte
    /// concatenation with no synthesized separator: `text` that must begin a
    /// new line carries its own leading `\n`, and a result that loses
    /// containment refuses `would_corrupt`.
    End,
    /// Set a frontmatter key (create-or-replace) — the property upsert verb,
    /// valid only on an `fm_key` target. `text` is the value, not the whole
    /// line: the server composes `{key}: {value}` from the target key, so the
    /// `fm_key` is the single source of truth. Replaces the key's line when it
    /// exists; creates it (synthesizing the `---` frontmatter block when the
    /// file has none) when absent. The insertion offset is server-derived from
    /// the document structure — no client byte offset (D-C1). A non-`fm_key`
    /// target or a multi-line value is `bad_request`.
    ///
    /// This is a VALUE-plane door (§ A.6.3a): `text` is a flat string, and the
    /// server ENCODES it through the one scalar encoder `set_property` writes
    /// through, so `[[x]]` lands `"[[x]]"` rather than a nested collection the
    /// substrate law would refuse. The two write doors share one grammar.
    Upsert,
}

/// A receipt address (v2 §6.1): ordinary markdown inside the hash domain —
/// any md path + block anchor. Per-request, never a wire requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptAddr {
    pub path: Path,
    pub anchor: String,
}

/// The pin riding a splice: a splice-sibling optional field, never its own op.
/// The splice's `path` is the pinning page (the page whose `meridian-lock`
/// block records the claim); these two fields say what it pins.
///
/// No actor field: a pin's mint identity is the splice's own `actor`, and a
/// caller-settable one here would let a caller forge a pin as somebody else.
///
/// `target` is carried verbatim into the lock's `ref` and `objects:` key —
/// this type parses no address, so a later `root:` prefix rides through
/// untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSpec {
    /// The page holding the pinned content (workspace-relative).
    pub target: Path,
    /// The selector inside `target`, tagged. The human spelling lives in the
    /// CLI coat (`mrd pin --section`), which converts through
    /// [`ReadSel::parse`] at its own door; that coat splits on `/`, so a
    /// `/`-bearing heading is pinnable through this field and not through the
    /// CLI sugar.
    pub selector: ReadSel,
    /// `--vibe`: additionally write the target's blob into git's object store
    /// (`git hash-object -w`), so the pin is retrievable before any commit
    /// references it. Absent/`false` computes the oid read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibe: Option<bool>,
    /// The proof half (§ A.3 proof law, `splice.pin.proof`): the `fp1.…`
    /// content-identity token the caller's own sections read served for the
    /// pinned section. Required when the splice carries a real session
    /// `actor` (absent refuses `pin_proof_required`); the bare CLI door may
    /// omit it, but a supplied token is always verified — trust excuses
    /// absence, never a wrong token. The engine recomputes the live token
    /// under the write flock and compares; no server-side read state exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The write-conflict half, optional: the section CAS token (`sec_rev`)
    /// the same read served. Consulted only when the fingerprint compare
    /// fails — a supplied stale value turns the refusal into
    /// `write_conflict{expected, actual}` (the world moved since the read);
    /// matching or absent leaves it `pin_proof_required` (bad token, or a
    /// moved world the caller gave no rev to tell apart).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sec_rev: Option<String>,
    /// `splice.pin.retire` (§ A.3 retire law): `true` drops the row of the
    /// pinning page's own lock that `target` + `selector` name AS STORED —
    /// the target is never loaded, so a row over a renamed or deleted section
    /// retires. Carries no proof: `fingerprint`, `sec_rev` and `vibe` beside
    /// it refuse at decode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retire: Option<bool>,
}

/// What a retire dropped — the response half of a [`PinSpec`] carrying
/// `retire: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinRetired {
    /// The retired row's target, as the lock spelled it plus `.md`.
    pub target: Path,
    /// The retired row's selector, in the tagged read grammar.
    pub selector: ReadSel,
    /// The `fp1.…` fingerprint the retired row recorded.
    pub fingerprint: String,
}

/// What a pin actually minted — the response half of [`PinSpec`], present
/// only when the request carried one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinFact {
    /// The pinned page, as given.
    pub target: Path,
    /// The canonical selector the engine resolved (never the caller's spelling,
    /// never a dewey ordinal) — the same key the read-mint gate looked up.
    pub selector: ReadSel,
    /// The minted `fp1.…` CID-token over the selector's own span.
    pub fingerprint: String,
    /// The lock's `objects[]` blob oid for the target file; absent when git
    /// could not answer (honest degradation — never a fabricated sha).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    /// The target's stable block id (slug-derived) — the handle a claim
    /// link decorates and a later rename-heal relocates by.
    pub anchor: String,
    /// `true` when this pin wrote `anchor` into the target (a re-pin reuses the
    /// id and promotes nothing).
    pub promoted: bool,
}

/// One v3 plan-level splice edit (`splice.plan_edits`): the put-plan
/// vocabulary, externally tagged.
///
/// Addresses are segments ([`HpathSeg`]) — the same §2.1 grammar
/// [`SecRef::Hpath`] takes and [`ReadRow::hpath`] publishes — so an address a
/// read publishes is an address a plan edit accepts, and two headings that
/// differ cannot collide.
///
/// The engine lowers each shape to native [`Edit`]s at the splice intake
/// (`wire-serve::plan`). v3-only at decode: a v2 session's `plan_edits` hits
/// the frozen unknown-field wall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEdit {
    /// Append to a section's subtree end — the § A.3 splice-hygiene
    /// composition applied engine-side (exactly one blank line at the block
    /// and section boundaries the splice touches; a list-item payload joins
    /// a trailing list flush). `rev` is the node-grain guard token, threaded
    /// to `if_node_rev`: an append changes existing content and is guarded
    /// like every other change.
    Append {
        hpath: Vec<HpathSeg>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
    /// Anchored replace; `all: true` replaces every occurrence (the host's
    /// read-modify-write moved engine-side). `rev` is the v2-domain node rev
    /// (blake3) threaded to `if_node_rev`; empty/absent = the relaxed write.
    Match {
        hpath: Vec<HpathSeg>,
        old: String,
        new: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
    /// Whole-section rewrite (destructive — requires `rev`). The composed
    /// content carries the § A.3 hygiene boundaries: one blank line under
    /// the section's own heading and one before a following heading.
    ReplaceSection {
        hpath: Vec<HpathSeg>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
    /// Create a new section — parent-append placement. An empty
    /// `parent_hpath` births a level-1 heading at document end (the
    /// document is the parent; §2.1 zero-segment hpath). `rev` is the
    /// PARENT's node-grain token (the document's, when `parent_hpath` is
    /// empty), threaded to the lowered append's `if_node_rev`: the birth
    /// changes the parent's bytes, so the parent's rev is the honest grain
    /// (Law A-1 at the create door).
    Create {
        parent_hpath: Vec<HpathSeg>,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
    /// Frontmatter set — value-span replace / insert-after-last-key /
    /// conditional quote (`yaml_safe_value`). Not native `at:upsert`: upsert
    /// inserts absent keys at first-key position, this inserts after the last
    /// key — divergent bytes.
    SetProperty {
        key: String,
        value: String,
        /// The file-grain guard: frontmatter semantics are file-scoped, so a
        /// key-line rev would guard the wrong grain; this carries the
        /// document's `file_rev`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
    /// Frontmatter REMOVE — the plan lane's door onto [`EditShape::Remove`]
    /// (§ A.6.6). Lowers to a native `remove` on the key's `fm_key` target.
    ///
    /// **A separate plan edit, never a spelling inside a `properties` map.**
    /// Every face that reaches [`PlanEdit::SetProperty`] carries that map as
    /// `{key: string}` — the Starlark `put(props=)` form is literally
    /// `BTreeMap<String, String>` and cannot hold a null — so expressing
    /// removal there would demand a SENTINEL value standing for absence. That
    /// is the confusion § A.6.6 exists to end, one layer up: the fleet already
    /// wrote `""` meaning "gone" precisely because absence had no name. A
    /// removal is named, or it is not expressed.
    ///
    /// An absent key refuses `ref_not_found` — the same non-idempotence the
    /// native shape carries, for the same reason (§ A.6.6).
    RemoveProperty {
        key: String,
        /// The file-grain guard, identical to [`PlanEdit::SetProperty`]'s:
        /// frontmatter semantics are file-scoped, so this carries the
        /// document's `file_rev`, not the key line's rev.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// v2 §4 requests — the op vocabulary
// ---------------------------------------------------------------------------

/// A request frame: `id` beside the op-tagged fields, exactly the §3.1 layout.
/// `id` is optional (shell-pipe debuggability); pipelining clients MUST send it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    #[serde(flatten)]
    pub op: Op,
}

/// One §4.4 set-form member (`splice.set`): a content file and its batch —
/// `edits` or `plan_edits`, the same mutual exclusion as the single form,
/// enforced at the strict decode wall per entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpliceFile {
    /// The content file this member edits.
    pub path: Path,
    /// The native batch (mutually exclusive with `plan_edits`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<Edit>,
    /// The plan-level batch (mutually exclusive with `edits`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_edits: Vec<PlanEdit>,
}

/// One §5.4 premise-list entry: `{scope?, scope_bytes?, fingerprint}`.
/// Exactly one of `scope`/`scope_bytes`, or neither for the root premise;
/// `fingerprint` is required (a token or the reserved `absent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardEntry {
    /// UTF-8 `Path` noun. Mutually exclusive with [`Self::scope_bytes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Path>,
    /// Base64url over the raw path bytes. Mutually exclusive with [`Self::scope`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_bytes: Option<String>,
    /// A spelled `Root`-family token, or the reserved non-hex `absent`.
    pub fingerprint: String,
}

/// The op vocabulary. Tag field is `op` (v2 §3.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// v2 §3.2 version handshake; `caps` discovery, never version sniffing.
    ///
    /// `contract` is an optional client-declared contract rev: absent or
    /// `"v2"` ⇒ the frozen v2 vocabulary (byte-for-byte), `"v3"` ⇒ the
    /// `fingerprint` vocabulary from the hello response onward. Absent ⇒
    /// serialized away, so the v2 request stays byte-identical.
    ///
    /// `workspace` is the resident-daemon handshake's workspace-target: the
    /// host path the client binds this connection to. The daemon resolves it
    /// (the ancestor walk), pins its storage drawer, warms its resident
    /// engine, and serves subsequent ops from that binding. Absent ⇒ a pure
    /// version handshake that binds nothing. An optional additive field on the
    /// frozen shape, like `contract`.
    Hello {
        proto: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        contract: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    /// v2 §4.1 the map: complete write kit (hpath + rev per section, anchors
    /// with revs, fm keys), header `file_rev` + ambient `root` in the response.
    Toc { path: Path },
    /// v2 §4.2 read one section, not the disk: full span bytes, rev = blake3
    /// of precisely those bytes. `sec` absent → whole file + `file_rev`.
    Cat {
        path: Path,
        #[serde(skip_serializing_if = "Option::is_none")]
        sec: Option<SecRef>,
    },
    /// v2 §4.3 full node inventory; `kinds` filters. An unknown value in
    /// `kinds` is `bad_request{unknown_kinds}`, loud.
    Extract {
        path: Path,
        #[serde(skip_serializing_if = "Option::is_none")]
        kinds: Option<Vec<String>>,
    },
    /// v2 §4.5 the walk plane: best-effort app-compatible two-stage walk over
    /// the raw Obsidian linktext. Location facts only — the response type has
    /// no rev field to return. `from` is mandatory: resolution is
    /// source-relative. `content:true` additionally returns the fragment
    /// bytes — still no rev.
    Resolve {
        from: Path,
        #[serde(rename = "ref")]
        r#ref: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<bool>,
    },
    /// v2 §4.4 the only write op under v2, batch-only (v3 adds the birth op
    /// [`Op::Create`]; `splice` stays the only op that edits an existing
    /// file): the Edit-tool semantic model is the wire write grammar. No
    /// client span field exists anywhere in a request, so wrong-offset writes
    /// are unrepresentable. Guardless, actor-less, receipt-less frames are
    /// legal at the wire forever; whether a scope requires them is the host's
    /// ratchet (§5.3). `actor`/`now` are wire inputs, never ambient (§9):
    /// opaque string and RFC 3339 string, recorded into receipts and Deltas,
    /// never generated.
    Splice {
        path: Path,
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// Receipts are per-request, never a wire requirement (§6.1): when
        /// named, the receipt append commits in the same batch as the content
        /// edit — one exchange, one reparse, one root advance (D-C3).
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<ReceiptAddr>,
        /// World-grain guard, checked first (§5.1): mismatch fails the whole
        /// batch `root_mismatch` → re-plan.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_root: Option<Root>,
        /// §4.4 batch law: everything except disk — same response shape,
        /// `root_after:null`, no receipt written.
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// The sanctioned bypass (§11.1 pt 3): a `--force` write escapes an
        /// armed binding-break / block refusal, and the skip renders as a
        /// `forced:` verdict, never silent. Absent/`false` is an ordinary gated
        /// write.
        #[serde(skip_serializing_if = "Option::is_none")]
        force: Option<bool>,
        edits: Vec<Edit>,
        /// `splice.plan_edits` (v3-only at decode): the plan-level batch,
        /// mutually exclusive with `edits` — the engine lowers these to
        /// native edits at the splice intake. Empty = the native form;
        /// serialization skips it so the frozen v2 request bytes never change.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        plan_edits: Vec<PlanEdit>,
        /// `splice.pin` (v3-only at decode): the pin rides the write
        /// choke-point as a sibling field, so its lock write lands in the same
        /// `commit_batch` — one flock, one rename — instead of a second
        /// flocked call. A pin-only splice carries no `edits`. Serialization
        /// skips it, so the frozen v2 request bytes never change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<PinSpec>,
        /// §5.4 one-premise sugar: narrows `if_root` to this PATH node.
        /// Pair with `if_root`; `scope` without the token is `bad_request`.
        /// `scope_bytes` is not a top-level splice field (§5.4 matrix).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Path>,
        /// §5.4 premise list. Sugar + list is legal: the sugar desugars to
        /// one more entry. Empty serializes away so frozen v2 bytes stand.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        guards: Vec<GuardEntry>,
        /// § A.2.1 opaque passthrough (cap `splice.fields`, v3-only at
        /// decode): string keys to string values, delivered to middleware
        /// verbatim as `ctx.fields`. The engine interprets NO key. Empty
        /// serializes away so frozen v2 request bytes stand.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, String>,
    },
    /// The §4.4 SET form (dotted cap `splice.set`, v3-only at decode): the
    /// same `"op":"splice"` tag carrying `files[]` instead of `path` +
    /// `edits`/`plan_edits` — strictly one form or the other (`bad_request`
    /// at decode when both or neither appear). Two or more entries, paths
    /// pairwise distinct; one request-level guard/actor/now/receipt/dry/force
    /// covers the whole set. The commit is sealed across the set:
    /// validate-all-then-apply, one fingerprint advance, one receipt entry
    /// naming every file, one Delta of N+1 files. No `pin` — the pin rides
    /// the single form (its pinning page is that form's `path`).
    ///
    /// Shares the `splice` tag: the production request door is the
    /// hand-rolled strict decoder, which routes on the presence of `files`.
    /// `skip_deserializing` states that in the type — plain serde
    /// deserialization resolves the tag to [`Op::Splice`] and is not a
    /// request door.
    #[serde(rename = "splice", skip_deserializing)]
    SpliceSet {
        /// The set members, each a content file and its batch.
        files: Vec<SpliceFile>,
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// One receipt entry rides the sealed set and names every file (§6.6
        /// anchor checked once).
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<ReceiptAddr>,
        /// World-grain guard, checked first (§5.1) — being world-grain it
        /// covers every member.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_root: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        force: Option<bool>,
        /// §5.4 one-premise sugar on the set form — same pair law as the
        /// single form. World-grain `if_root` without `scope` covers every
        /// member; a scoped sugar is one more list entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Path>,
        /// §5.4 premise list on the set form.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        guards: Vec<GuardEntry>,
    },
    /// The birth op (v3-only at dispatch): births one file through the same
    /// guarded door every in-process caller uses
    /// (`wire_serve::write::create`) — path confinement → the machinery floor
    /// (`.git`, `.meridian`, `meridian`, `receipts` refuse `bad_path` at any
    /// depth) → reserved-journal guard → world guard → the four birth guards
    /// → the gate seam → the `if_absent` CAS at the disk edge → root advance
    /// → birth Delta → journal row. This op forwards; it does not
    /// re-implement.
    ///
    /// `body` is the newborn's full bytes, byte-transparent — the engine mints
    /// no template here. An occupied path refuses `cas_mismatch` (recovery
    /// `refresh`) and nothing lands.
    ///
    /// No `force` field: the guarded door carries no forced-birth escape, so
    /// admitting the key would advertise a bypass that does not exist. A
    /// `force` on this op hits the strict field wall.
    Create {
        path: Path,
        /// The newborn's full bytes, verbatim (no template, no engine authoring).
        body: String,
        /// §9: recorded exactly as given into the birth Delta and journal row.
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// §9: RFC 3339, format-validated never generated — the journal row's
        /// clock comes from the caller, so a malformed `now` is `bad_request`.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// The §5.1 world-grain guard: mismatch refuses `root_mismatch` and
        /// nothing is born.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_root: Option<Root>,
        /// Rehearsal: everything except disk — no file, no journal row, no root
        /// advance. A dry birth still refuses a would-be clobber.
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// § A.2.1 opaque passthrough on the birth door (cap `splice.fields`,
        /// v3-only at decode) — same law as the splice field.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, String>,
    },
    /// § A.3 remove door (v3-only, cap `remove`): guarded file death — the
    /// birth op's twin. The record's whole-file rev is the mandatory guard
    /// (remove-what-you-read); the engine recomputes the referential check
    /// under the write flock, so any inbound wikilink/embed/ambient-pin edge
    /// refuses `remove_refused{referrers}` and the unlink never runs.
    ///
    /// No `force` field: the one irreversible op is the one door with no
    /// escape hatch (the forced-birth precedent applied to death). A `force`
    /// on this op hits the strict field wall.
    Remove {
        path: Path,
        /// Remove-what-you-read: the record's whole-file rev from the
        /// caller's read. Schema-optional per § A.1 (a rev-less frame still
        /// decodes); absent it refuses `guard_required` after decode. Stale
        /// it refuses `cas_mismatch{expected,actual}`.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_file_rev: Option<NodeRev>,
        /// §9: recorded exactly as given into the death Delta and journal row.
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// §9: RFC 3339, format-validated never generated.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// The §5.1 world-grain guard — honored when present, never demanded
        /// (the referential check is recomputed in the critical section, so
        /// the world guard adds convergence cost, not safety). Mismatch
        /// refuses `root_mismatch` and nothing dies.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_root: Option<Root>,
        /// Rehearsal: guards, referential check and verdicts, no disk. A dry
        /// remove still refuses a referenced or drifted record.
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
    },
    /// § A.14 replication door (v3-only, cap `replicate`): whole-file bytes a
    /// peer desk committed, landed verbatim, `meridian-lock` block included.
    /// Only the process receiving peers' records sends it. No `dry` (no rule runs that could change the
    /// bytes) and no `force`.
    Replicate {
        path: Path,
        /// The whole file, verbatim.
        body: String,
        /// The file rev the writing desk's engine answered: `body` must hash
        /// to it, so a cut body never lands.
        rev: NodeRev,
        /// The rev the writing desk's commit replaced, never one just read from
        /// the local file. Exactly one of this and `if_absent`; neither refuses
        /// `guard_required` after decode.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_file_rev: Option<NodeRev>,
        /// `true`: the writing desk's commit was the file's birth.
        #[serde(skip_serializing_if = "Option::is_none")]
        if_absent: Option<bool>,
        /// §9: recorded exactly as given into the Delta.
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// §9: RFC 3339, format-validated never generated.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
    },
    /// § A.14 batch replication door (v3-only, cap `replicate.batch`): bounded
    /// batch of peer-committed files landed atomically under one write flock
    /// and one memo hold. Shares the `replicate` tag: the hand-rolled strict
    /// decoder routes on the presence of `files`.
    #[serde(rename = "replicate", skip_deserializing)]
    ReplicateBatch {
        files: Vec<ReplicateFile>,
        /// §9: recorded exactly as given into the Delta.
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// §9: RFC 3339, format-validated never generated.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
    },
    /// § A.10 pin-graph context assembly (v3-only, cap `walk`): up (default)
    /// = what `path` draws from, transitively; `down: true` = who pins it —
    /// the dependents listing and blast radius. `depth` bounds the hops
    /// (`1` = direct edges). Read-only; computed per query, never stored;
    /// every answer cites the doc revs it read.
    Walk {
        path: Path,
        #[serde(skip_serializing_if = "Option::is_none")]
        down: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
    },
    /// § A.13 the lock plane (v3-only, cap `pins`): every `meridian-lock` pin
    /// the workspace declares, coloured. No parameters. Read-only; computed
    /// per query, never stored.
    Pins,
    /// § A.11 corpus SQL (v3-only, cap `sql`): one SQL statement over the
    /// workspace's fingerprint-pinned projection cache, served by the
    /// resident engine (sql lifecycle-B ruling, 2026-08-14 — which knowingly
    /// supersedes §10.4's no-view-organ close for sql; the daemon is the
    /// file's single owner and the wire carries results, never a file path).
    Sql {
        /// The SQL statement, verbatim. One statement — multi-statement
        /// input silently drops all result sets but the last, so faces
        /// refuse it before the wire.
        query: String,
        /// Allow committed rows to predate entry during contention.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        snapshot: bool,
    },
    /// § A.11.1 (v3-only, cap `sql_worktree`): the same SQL answered over
    /// another checkout of the workspace, which the daemon reads and holds
    /// nothing of.
    SqlWorktree {
        /// The checkout's absolute path on this machine.
        worktree: String,
        /// The statements, answered in order over one reading of the checkout.
        queries: Vec<String>,
    },
    /// v2 §4.7 integrity read: the current workspace root cursor + `seq`.
    /// Bare (both scope fields absent) is the world mint, byte-identical to
    /// v2. Under the `scoped-guards` cap the same tag takes optional `scope`
    /// (a [`Path`]) or `scope_bytes` (base64url raw path) — exactly one; both
    /// is `bad_request` (§4.7 mint-pair). The v1 `path`-on-root guard is
    /// still gone; this is the mint arm, not a write guard.
    Root {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Path>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_bytes: Option<String>,
    },
    /// v2 §4.7 replay. The response carries Delta batches byte-identical to
    /// the live notification frames (§7.3).
    Diff { from_root: Root, to_root: Root },
    /// v2 §4.6 the corpus fact op: the outgoing edge map,
    /// `resolvedLinks`/`unresolvedLinks` shape. `path` absent → whole-corpus
    /// edge map. Corpus-wide ⇒ the response carries the §10.1 staleness
    /// triple; `require_root` is the opt-in strictness knob → `stale_view`
    /// refusal (§10.2), retry class.
    Links {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<Path>,
        #[serde(skip_serializing_if = "Option::is_none")]
        require_root: Option<Root>,
    },
    /// v2 §4.7 the push path, cursor-identity grammar (B-01): a live
    /// subscribe carries NO cursor (`{"op":"sub"}`) and anchors at the acked
    /// tip; a resumption carries the full cursor
    /// (`{"op":"sub","tree_instance":I,"from_seq":N}`), instance evaluated
    /// before any sequence compare. The ack reuses the `{root, seq}` body
    /// plus `tree_instance` — where a client learns its cursor — then
    /// Notification frames each carry one Delta batch (§7.1). `from_seq`
    /// catchup is valid only within one tree instance; a dead instance or a
    /// `from_seq` outside the retained history → `root_unknown` →
    /// diff-by-root. `from_seq` WITHOUT `tree_instance` — anchoring by
    /// number alone — refuses `bad_request` with the upgrade teaching
    /// ([`sub_upgrade_teaching`]); instance without `from_seq` is half a
    /// cursor and refuses the same way ([`sub_half_cursor_teaching`]).
    Sub {
        #[serde(skip_serializing_if = "Option::is_none")]
        tree_instance: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        from_seq: Option<u64>,
    },
    /// The COMPOSED read op (v3-only): addressing + content + render at ONE
    /// engine snapshot — one round trip replacing the `extract`→`cat`→render
    /// 3-hop split. Absent from the frozen v2 `caps`, so a v2 session
    /// answers `unknown_op`; the v3 hello projection advertises it.
    ///
    /// `sections` IS the mode: present → a sections read, absent → the toc
    /// read (an explicit `mode` on the wire is an unknown field the strict
    /// decode refuses; the retired `frag` field refuses the same way).
    /// `toc` scopes the shape table to one section subtree; `display_path`
    /// is the caller's path spelling for the rendered header line (defaults
    /// to `path`) — the engine never invents host paths.
    ///
    /// No `actor` field: a read is identity-free and side-effect-free as a
    /// type-level fact (§ A.3 proof law — the engine records no reads, so a
    /// reader's identity would serve nothing). The retired field refuses at
    /// the strict decode like any unknown field.
    Read {
        path: Path,
        /// The whole-call subtree scope, ONE selector in the tagged read
        /// grammar ([`ReadSel`]): a heading path or a dewey ordinal resolves
        /// to one section — the scope is that section plus its descendants.
        /// The anchor arm refuses: a block has no subtree (F-R3, 2026-08-13).
        /// Mutually exclusive with `sections` — the serve refuses both.
        #[serde(skip_serializing_if = "Option::is_none")]
        toc: Option<ReadSel>,
        /// Document-absolute section selectors, each in the tagged read
        /// grammar ([`ReadSel`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        sections: Option<Vec<ReadSel>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        display_path: Option<String>,
    },
    /// The def-conformance verdict op (v3-only, like `read`): rebuild the
    /// candidate from put-plan-vocabulary `edits` over the current bytes at
    /// `path`, judge prev→candidate against the def layer, return the
    /// refuse/repairs/forced verdict. Never a write path: no flock, no CAS,
    /// no journal, no disk mutation.
    ///
    /// `target` is the caller's absolute path spelling (a raw host string, not
    /// a wire [`Path`]): it labels the refusal strings verbatim and anchors
    /// the def-layer discovery walk. `now` is the caller's clock
    /// (RFC3339); close-stamp repairs derive from it (§9: the engine mints no
    /// time). `actor` rides for verdict context, never authz.
    CheckWrite {
        path: Path,
        target: String,
        actor: String,
        now: String,
        edits: Vec<CheckWriteEdit>,
    },
    /// Mount-table discovery (§ A.5, v3-only at dispatch): the live root
    /// registry. No parameters, and machine-scoped — the table is what
    /// `~/MERIDIAN.md` binds for the whole machine, not a property of any
    /// workspace, so no workspace binding is required: the caller discovery
    /// exists for is exactly the agent that does not know a root yet.
    Mounts,
    /// In-process script submission (§ A.7, v3-only at dispatch): one frame
    /// carries the run plane's script entry — the daemon evaluates the
    /// program in-process against the entry world and answers the
    /// `ScriptTrace` as the body (a run-plane shape, deliberately NOT a
    /// [`ResponseBody`] variant: the trace embeds the §4.4 splice response
    /// verbatim, and one commit-fact shape means no wire re-typing).
    ///
    /// Every field but `source` is optional, exactly as at the CLI entry.
    /// `if_root` is the caller's own pre-eval fast-fail pin (the commit's
    /// §5.1 guard is the ENTRY fingerprint always, engine-supplied);
    /// `expect_armed` is the pre-splice armed-set gate (run-plane
    /// § Sub-amendment); `actor`/`now` thread to the commit splice per §9.
    Script {
        /// The program: the module top level IS the body.
        source: String,
        /// The caller's arguments — an inert dict, string keys and values.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        args: BTreeMap<String, String>,
        /// Host-enumerated paths, no content; sorted at decode. A member
        /// containing `*` is a pattern (§ A.7): the daemon expands it at
        /// entry against the entry world, records the row, and binds the
        /// expanded list.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// The §6 receipt address, threaded to the commit splice verbatim.
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<ReceiptAddr>,
        /// The caller's own pre-eval world pin: mismatch against the entry
        /// fingerprint refuses with zero evaluation (`conflict` trace).
        #[serde(skip_serializing_if = "Option::is_none")]
        if_root: Option<Root>,
        /// Rehearsal: the commit splice carries `dry:true`; nothing lands.
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// The armed-set expectation: a digest that does not match the rows
        /// this attempt armed (after rev threading) refuses BEFORE the
        /// splice is issued.
        #[serde(skip_serializing_if = "Option::is_none")]
        expect_armed: Option<String>,
        /// Effects mode (§ A.7 effects paragraph, script-effects ruling
        /// 2026-08-13): the effect builtins the program may use. Absent =
        /// pure script; present switches the execution model to the LIVE
        /// program. Closed set today: `run`, `token_count`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        effects: Vec<String>,
        /// The host-minted identity base for live `run()` calls
        /// (`<invocation>-r<K>`); required exactly when `effects` is
        /// present (§9 — the engine mints no identity).
        #[serde(skip_serializing_if = "Option::is_none")]
        invocation: Option<String>,
        /// The harness measuring endpoint for the `token_count` effect
        /// (`token_count` ruling leg B, 2026-08-13): a unix-socket path the
        /// live host dials per call, speaking the consumer daemon's NDJSON
        /// `token_count` verb. Rides EXACTLY when `effects` names
        /// `token_count` — the consumer sends it only then, and the engine
        /// holds no default (no endpoint = the builtin refuses "unbound").
        #[serde(skip_serializing_if = "Option::is_none")]
        token_count_endpoint: Option<String>,
        /// §5.4 one-premise sugar on `script`. Inapplicable in effects mode
        /// (the no-guard ruling). Pair law matches splice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Path>,
        /// §5.4 premise list on `script`. Caller premises are widening only
        /// (run-plane §4.6); the commit's authority is the touch set.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        guards: Vec<GuardEntry>,
    },
    /// Page-task execution over the wire (§ A.8, v3-only at dispatch): a
    /// LIST of targets on the bound workspace, run sequentially in list
    /// order through the run plane's own seam. Each target answers for
    /// itself in a per-target row; no aggregate boolean exists in the body
    /// (a run-plane shape, deliberately NOT a [`ResponseBody`] variant —
    /// the rows embed the plane's own report object verbatim).
    ///
    /// `invocation` is the host-minted identity base (§9: the engine mints
    /// none); per-target ids derive as `<invocation>-t<index>`. There is no
    /// receipt, capability, timeout, or code field by design — receipts are
    /// engine-appended under the plane's own convention, authority and
    /// deadline resolve from the corpus, and the wire carries names, never
    /// code.
    ///
    /// *Amended 2026-08-23 (hook-support design § 2.2; caps `run.mode` and
    /// `run.input`).* A target may carry a [`RunMode`], selecting the LOAD
    /// or FIRE path instead of the shipped task path. Two of the absences
    /// above are amended FOR MODE-BEARING TARGETS ONLY: `timeout_ms` and
    /// `budget` ride as caller CEILINGS (effective limit = `min(declared,
    /// ceiling)`), and `source` carries draft page bytes that FORCE `dry`,
    /// so nothing ever runs live from wire bytes — "the wire carries names,
    /// never code THAT RUNS". A task target keeps every absence verbatim.
    Run {
        /// The targets, 1..=64, run sequentially in list order.
        targets: Vec<RunTarget>,
        /// The host-minted, path-safe identity base for this call.
        invocation: String,
        /// Load-phase source evaluated before each block's own top level
        /// (cap `run.mode`) — ONE per call, shared by every mode-bearing
        /// target. Keyed by its blake3 in the module cache; a prelude that
        /// faults — or that carries CONSENT MATERIAL, a declaration or an
        /// `exec` value, since consent is page-authored — refuses
        /// `prelude_invalid` at the mode door, before any block of the page
        /// is loaded, for load and fire alike. It needs
        /// no `load()`: it is source evaluated ahead of the module, not a
        /// loadable unit (`load()` is a parse error in this dialect), and it
        /// buys a `NameError` on a typo at load instead of at fire.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prelude: Option<String>,
        /// The caller's identity, threaded into the run receipt's actor
        /// fact per §9. Absent stays absent (the CLI's self-label rules).
        #[serde(skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
        /// Caller-supplied time fact per §9; the engine reads no clock.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// § A.2.1 opaque passthrough for run-plane births (`md.create`,
        /// the declared-task birth cap): delivered verbatim to middleware as
        /// `ctx.fields` on every birth this run commits. The engine
        /// interprets NO key. Optional — #27 freeze adds no required field;
        /// hosts attach it only when hello advertises `run.fields`.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, String>,
        /// The caller's ambient directory, workspace-relative (md-create-
        /// ambient-paths ruling, shape (c), 2026-08-18): a BARE `md.create`
        /// path this run births resolves under it — the face path law ("a
        /// bare path stays ambient in your session directory") carried onto
        /// the run plane's birth lane. A rooted `root:path` birth target is
        /// unaffected (explicit, § 4.1). Optional — #27 freeze adds no
        /// required field; hosts attach it only when hello advertises
        /// `run.ambient`, resolved per call from the caller's own identity,
        /// never a page-hardcoded dir.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ambient: Option<String>,
    },
}

/// Which path one § A.8 target takes. ABSENT is the shipped task path — the
/// enum names only the two added modes, so "no mode" cannot be spelled two
/// ways (hook-support design § 2.2, § 2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunMode {
    /// Evaluate the page's starlark blocks' top levels in the PURE load
    /// environment and answer each block's `declare()` dict. Applies
    /// nothing: `bash` and the md constructors are unbound at load, so a
    /// top-level effect is a `NameError`, loud.
    Load,
    /// Call ONE declared block's frozen entry with a JSON `input` and answer
    /// its return value as JSON plus the md effects it applied through the
    /// ordinary write doors.
    Fire,
}

impl RunMode {
    /// The wire spelling, for refusal texts that must name what they read.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Load => "load",
            RunMode::Fire => "fire",
        }
    }
}

/// Caller CEILINGS on one mode-bearing target's evaluation (cap `run.mode`).
/// Never a grant: the effective limit is `min(declared, ceiling)`, so a
/// ceiling can only narrow what the page already allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalBudget {
    /// Interpreter step ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
    /// Heap ceiling in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem: Option<u64>,
}

/// One § A.8 run target: an addressed task block plus its contract inputs.
/// Names only — no code rides the wire.
///
/// *Amended 2026-08-23:* six optional, cap-gated fields join the closed set
/// for the load/fire modes. Every shipped field keeps its meaning; the
/// additions are refused by NAME on an engine that has not negotiated the
/// caps, which is what makes client/server skew loud instead of silent.
///
/// `Eq` is NOT derived: `input` is arbitrary JSON, and `serde_json::Value`
/// is only `PartialEq` (a float cell has no total equality). The enclosing
/// [`Op`] is `PartialEq`-only for the same reason, so nothing is lost here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunTarget {
    /// Workspace-relative page path. Required on every target except a
    /// `source` target, which carries its bytes instead.
    pub page: String,
    /// Task name; absent means the plane's single-task default applies
    /// (several declared tasks answer the listing refusal row). Exclusive
    /// with `mode` — a fire addresses a BLOCK, a task run addresses a NAME.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Positional task args, contract-validated by the plane. Refused on a
    /// mode-bearing target: a fire's one input channel is `input`, and argv
    /// belongs to the task contract.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Declared env pairs, contract-validated by the plane. On a fire this
    /// is the EXEC'D entry's process overlay; a non-empty `env` on an
    /// evaluated-entry fire refuses, because no process exists to receive
    /// it and this door does not ignore silently.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The plane's dry leg: effects listed / bash shown, nothing applied.
    /// Unchanged on a fire (it rehearses effects, not recording); inert on a
    /// load, which applies nothing anyway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry: Option<bool>,
    /// Cap `run.mode`. Absent = the shipped task path, byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RunMode>,
    /// Cap `run.mode`. The `^id` anchor of a declared block (§2.4's
    /// `[A-Za-z0-9-]` charset, carried WITHOUT the `^`). Required with
    /// `mode: fire`; refused with `task` and on a `mode: load` target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// Cap `run.input`. The fire's input, bound as a REAL starlark value —
    /// dict / list / str / int / float / bool / None — not a dict of
    /// strings. Refused on a `mode: load` target and on a task target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    /// Cap `run.mode`. Wall-clock ceiling in milliseconds for ONE
    /// mode-bearing target. Refused on a task target, where the declaring
    /// root's config owns the deadline (§ A.8's named absence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Cap `run.mode`. Interpreter ceilings for one mode-bearing target.
    /// Refused on a task target, for the same reason as `timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<EvalBudget>,
    /// Cap `run.mode`. A draft's page bytes instead of `page` — the one
    /// place this amendment relaxes a shipped requirement. FORCES `dry`:
    /// nothing runs live from wire bytes and no write door is reachable, so
    /// § A.8's "the wire carries names, never code" survives as "never code
    /// THAT RUNS".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl RunTarget {
    /// A SHIPPED task target: the `mode`-less row, addressed by task NAME.
    ///
    /// Named rather than `..Default::default()` on purpose — the call site
    /// then states which of the two contracts it means, and a reader does
    /// not have to count six `None`s to find out. Every mode-bearing field
    /// is absent here by construction, so this constructor cannot
    /// accidentally build a fire.
    #[must_use]
    pub fn task_target(
        page: String,
        task: Option<String>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        dry: Option<bool>,
    ) -> Self {
        Self {
            page,
            task,
            args,
            env,
            dry,
            mode: None,
            block: None,
            input: None,
            timeout_ms: None,
            budget: None,
            source: None,
        }
    }

    /// Which path this target takes. `None` is the shipped task path — the
    /// one place that fact is spelled, so no arm re-derives it from
    /// `mode.is_some()` and drifts.
    #[must_use]
    pub fn mode(&self) -> Option<RunMode> {
        self.mode
    }
}

// ---------------------------------------------------------------------------
// v1 §5.2 the node object (extract) + v2 §4.1 the toc row
// ---------------------------------------------------------------------------

/// Node kinds, v1 enum — declaration order IS the frozen sort-tiebreak ordinal
/// (`frontmatter` = 0 … `comment` = 10, v2 §4.3 carries the v1 §5.2 order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    Frontmatter,
    Heading,
    Fence,
    InlineCode,
    Anchor,
    Wikilink,
    Embed,
    Callout,
    Task,
    Table,
    Comment,
}

/// The wire node (v1 §5.2, as amended): kind + span + prefix window, `hpath`
/// on headings only — in the §2.1 mint grammar (`HpathSeg`) —
/// `unterminated` present only when true, `info` per-kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub kind: NodeKind,
    pub span: Span,
    /// Prefix law (v1 §5.2, frozen): 16-byte window clamped at EOF, valid-UTF-8
    /// head decoded, trailing split-multibyte bytes escaped `\xhh`. Both sides
    /// compute it and MUST agree bit-for-bit.
    pub text_prefix_16b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpath: Option<Vec<HpathSeg>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unterminated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<Info>,
    /// v2 §3.2 S2/L22 law: MUST on every `toc`/`cat`/`extract` node whenever
    /// `splice ∈ caps`; clients MUST tolerate its absence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_rev: Option<NodeRev>,
    /// v3-additive: the dewey ordinal ("1.2.1") on heading nodes. Never
    /// emitted on a v2 session — the frozen v2 bytes carry no such key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<String>,
    /// v3-additive: the `strings.Fields` word count over the heading's
    /// subtree-inclusive content span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<u64>,
}

/// One `toc` row (v2 §4.1): the complete write kit for one node. Row shapes,
/// worked in the contract: frontmatter rows carry `keys`; heading rows carry
/// `level` + `hpath` + `content_span`; anchor-bearing block rows carry
/// `anchor` and echo their host block kind (the worked anchor row is
/// `"kind":"list_item"` — outside the closed extract enum, so `kind` here is
/// the open string the tolerant-client law already covers, v2 §3.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TocNode {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpath: Option<Vec<HpathSeg>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    pub span: Span,
    /// Serves heading-preserving display; mints nothing (v2 §1 — one rev per
    /// node, over full span bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_span: Option<Span>,
    pub node_rev: NodeRev,
    pub text_prefix_16b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
}

/// One composed-read toc row (v3-only): the host-face addressing facts —
/// dewey ordinal `n`, heading `depth`, raw `title`, the `hpath` address,
/// `strings.Fields` `words` over the subtree-inclusive content span, and the
/// section CAS token `sec_rev` — plus the authz facts `span` and
/// `content_span`. With the [`ReadAnchor`] plane, the response answers
/// governing-section derivation by byte containment: keep every heading row
/// whose span contains an anchor's start byte.
///
/// One row shape, the heading: `depth >= 1` always; `content_span` present
/// when the section has content (heading-excluded, subtree-inclusive). The
/// `^id` anchor rows live in `anchors[]`, never in this array — a consumer
/// that iterates `toc` structurally cannot meet a second row class.
///
/// `hpath` stays root-prefix-learnable, and spans are intra-file byte
/// offsets, root-independent by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRow {
    pub n: String,
    pub depth: u32,
    pub title: String,
    /// The address, as segments — the §2.1 grammar `put` takes in
    /// `target.hpath`, so the address this row publishes is one the write
    /// plane accepts unmodified; the read→put loop closes off this row.
    ///
    /// Per-segment `n` rides only where the raw text is ambiguous among its
    /// same-parent siblings. An unconditional `n` would keep silently
    /// resolving after a duplicate appeared; a minimal address refuses loud
    /// instead.
    pub hpath: Vec<HpathSeg>,
    pub words: u64,
    pub sec_rev: NodeRev,
    /// Full node span, heading-inclusive and subtree-inclusive — the
    /// containment fact an anchor's start byte is tested against.
    pub span: Span,
    /// The heading-excluded, subtree-inclusive content span. Absent on
    /// content-less headings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_span: Option<Span>,
}

/// One composed-read `^id` anchor: the block-anchor plane of the addressing
/// table, served in its own always-emitted array so no `toc` consumer can
/// receive a row class it does not expect.
///
/// Carries exactly what containment needs: the block id and the block-leaf
/// span. Spans are intra-file byte offsets, root-independent by
/// construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadAnchor {
    /// The block id without the `^` marker.
    pub anchor: String,
    /// The block-leaf span.
    pub span: Span,
    /// The block's CAS token (`node_rev` over the leaf span) — §4.2's "toc is
    /// the complete write kit: … anchors WITH THEIR REVS"; the write kit is
    /// complete only if a host can thread this to `if_node_rev` without a
    /// second read (the daemon's under-flock autofill for rev-less block
    /// writes, W-2).
    pub rev: NodeRev,
}

/// One composed-read frontmatter key fact — the map tense of the frontmatter
/// plane (wire-contract § A.3): the key, its value as stored, and the full
/// key grain's span + CAS token, all at the same snapshot as the rest of the
/// body. One row per top-level key, document order, first occurrence wins
/// (the model's flat parse is the keys authority).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadProp {
    /// The top-level frontmatter key — the same string the §2.1 `fm_key`
    /// form addresses, so the read→set loop closes off this row.
    pub key: String,
    /// The key line's value as stored: the colon remainder,
    /// whitespace-trimmed, quotes kept. A block value (indented continuation
    /// lines) serves the key line's own remainder — empty when that line
    /// carries none; nothing is re-serialized (no YAML library).
    pub value: String,
    /// The full key grain span (the key line plus its indented continuation
    /// lines), intra-file byte offsets, root-independent.
    pub span: Span,
    /// The key's CAS token: blake3 over the grain span bytes, 16 hex — the
    /// SAME token `cat` on the `fm_key` node serves and `if_node_rev`
    /// compares (one rev per node, §5.1 — no second derivation).
    pub prop_rev: NodeRev,
}

/// Why an [`ReadUnresolved`] selector failed (wire-contract § A.3, unresolved
/// plane) — a closed vocabulary, one reason per row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedReason {
    /// Nothing carries the address.
    NoMatch,
    /// A heading or dewey selector matched more than one node.
    Ambiguous,
    /// More than one block carries the `^id`.
    DuplicateAnchor,
    /// The id exists on the page, but its host block kind is outside the
    /// read face's anchor plane — distinct from [`Self::NoMatch`] because
    /// the honest remedy differs (the P2-c truth-telling row).
    UnaddressableHost,
}

/// One nearest-id row on an anchor miss (wire-contract § A.3): the candidate
/// pool spans every `^id` on the page, non-addressable hosts included, and
/// `kind` is what lets a render teach the host-kind gate on such a candidate
/// instead of implying absence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadNearestAnchor {
    /// The id without its `^` marker, as everywhere on this wire.
    pub anchor: String,
    /// The host block kind — the same open string the toc anchor row echoes.
    pub kind: String,
}

/// One failed section selector on the composed read — a row of the
/// `unresolved` plane (wire-contract § A.3): the machine tense of the
/// partial-read `notice`, derived from the same resolution pass as the
/// prose, so the two cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadUnresolved {
    /// The failed selector, echoed in its own request grammar.
    pub sel: ReadSel,
    pub reason: UnresolvedReason,
    /// [`UnresolvedReason::Ambiguous`] only: each candidate's machine address
    /// (§2.1 `n`-carrying segment array), refusal order. Always serialized;
    /// empty on every other reason — a duplicated block id has no
    /// per-candidate machine address (the door-symmetry law).
    #[serde(default)]
    pub candidates: Vec<Vec<HpathSeg>>,
    /// [`UnresolvedReason::DuplicateAnchor`] only: how many blocks carry the id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// [`UnresolvedReason::UnaddressableHost`] only: the true host kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Anchor-[`UnresolvedReason::NoMatch`] only: the nearest live ids over
    /// the whole-page pool. Empty when the page carries no `^id` at all.
    #[serde(default)]
    pub nearest: Vec<ReadNearestAnchor>,
}

/// One composed-read resolved section (v3-only): the selector that hit, its
/// address + CAS token, the raw content — the verbatim bytes `sec_rev` was
/// minted over, so the row is self-verifying and a `put` built from it
/// round-trips (elision applies to `rendered_text` only) — and the word count
/// over that raw content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSectionOut {
    /// The selector that hit, echoed in the caller's own tagged grammar — a
    /// caller pairing responses with requests compares structure to structure,
    /// never re-parsing a string to learn which plane it asked about.
    pub sel: ReadSel,
    /// The section's address as segments (see [`ReadRow::hpath`]). Empty on
    /// `^id` sections: their put grammar is `{"anchor":id}`, and the id rides
    /// `sel` un-sanitized, so there is no heading address to publish and none
    /// is invented.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hpath: Vec<HpathSeg>,
    pub sec_rev: NodeRev,
    /// The section's own `fp1.…` content-identity token — the pin-proof half
    /// a later `splice.pin` of this section carries back (§ A.3 proof law).
    /// Absent only when the span holds no fingerprintable content (a
    /// marker-only block), which is exactly a section no pin could claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The section's own word count, over the raw `content` bytes below —
    /// the same number `toc[].words` publishes for this section, and the same
    /// one the rendered head carries whatever elision or decoration did to
    /// the projection (the counting law, wire-contract § A.3).
    pub words: u64,
    pub content: String,
}

/// One `check_write` plan edit (v3-only): the put-plan vocabulary the
/// daemon face speaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckWriteEdit {
    pub op: String,
    /// The address, as segments — the same `{h, n?}` grammar `sec.hpath`
    /// takes and the read face publishes; the committer takes the same
    /// shape, so pre-flight and committer cannot be two answers to one
    /// question. The single-segment forms ride here too: `[{h:"^task1"}]`
    /// for a block, `[{h:"status"}]` for a frontmatter key.
    pub at: Vec<HpathSeg>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub find: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rev: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// The `check_write` refusal: `class` picks the host's render template —
/// `rebuild` (the candidate could not be built) vs `verdict` (the severity
/// ladder refused). `code`/`message`/`remedy` ride verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckWriteRefuse {
    pub class: String,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remedy: String,
}

/// One close-stamp autofill: the host folds it into the same atomic write as
/// a system-authored property set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckWriteRepair {
    pub key: String,
    pub value: String,
}

/// One `mounts` row (§ A.5): what this machine can say about one declared
/// root. Word fields are open strings on the wire — the tolerant-client law
/// covers each; the engine's own closed type (`MountState`) lives in
/// `config` and is projected here verbatim. There is no `kind` field: the
/// taxonomy left the schema, and a row field nobody can act on is a field
/// the wire does not carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRow {
    /// The canonical `MountName` — the bindable layer's spelling, lowercase
    /// `[a-z0-9-]` (`address-grammar.md` § 4.3).
    pub name: String,
    /// The `MountState` reason word verbatim, ONE spelling across the human
    /// line, `--json`, and this wire (`bound`, `grey(…)`, `red(…)`). Every
    /// word but `bound` refuses: a client gates on `state == "bound"` and
    /// treats an unrecognized word as not-bound — the tolerant-client law
    /// applied to an open-for-amendment word set.
    pub state: String,
    /// The canonical bound path, post-canonicalization — the same handle
    /// `hello` returns as `workspace`. Present exactly when the binding
    /// canonicalized; absent at least on `grey(path-unseeable)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The declared-primary designation (`meridian-md-schema.md` §5.1):
    /// serialized as literal `true` exactly on the designated row, absent
    /// everywhere else — absence is the only "not primary" spelling on the
    /// wire, mirroring the config grammar. A binding ROLE for fleet hosts;
    /// the engine reports it verbatim and never acts on it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary: bool,
    /// The second spelling this root answers to (`meridian-md-schema.md`
    /// §5.1b) — present exactly on a row whose block declares `alias:`, absent
    /// everywhere else, mirroring the config grammar. A LOOKUP spelling only:
    /// a `root:path` resolves by name first and only then by alias, and every
    /// canonical echo a client receives back — receipts, pins, `mint {…}`
    /// paths, `sub` rows — carries [`MountRow::name`], never this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// One reached walk edge (§ A.10): depth-tagged, color-computed per query.
/// The color splits into a stable `color`/`reason` pair plus the reason's
/// One `sql` result column (§ A.11): the name `DuckDB` reports and a
/// friendly type word — the same pair the CLI's `--json` frame carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlCol {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

/// One statement's answer in a `sql_worktree` reply (§ A.11.1): § A.11's
/// cells and error words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SqlAnswer {
    pub columns: Vec<SqlCol>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub row_count: u64,
    /// The engine's SQL error, verbatim. `None` = the rows are the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// free-text `detail` — the same projection the CLI's `--json` face renders
/// (`view::walk::color_tone` / `color_reason` / `color_detail`), ONE spelling
/// across the human line, `--json`, and this wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkRow {
    /// Hops from the walked root (direct edge = 1).
    pub depth: u32,
    /// Canonical selector of the reached end (target for up, dependent for
    /// down) — the lock row's address spelling, `root:`-qualified when the
    /// claim crosses roots.
    pub selector: String,
    /// The pinned rev; absent = declared-only / grey.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// The color tone: `green` | `red` | `grey`.
    pub color: String,
    /// The stable reason word (`content-drifted`, `unmounted`, …); absent
    /// exactly on green.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The reason's free-text detail, when the color model carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The teaching for the row's refusal-shaped colors; absent for every
    /// color that teaches nothing, so the field never invents advice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teaching: Option<String>,
}

/// One § A.13 pin row: a `meridian-lock` pin with its colour, in the
/// [`WalkRow`] colour spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinRow {
    /// The page carrying the lock, workspace-relative.
    pub holder: String,
    /// The lock row's object, verbatim — `root:`-qualified across roots.
    /// Absent on a `lock-refused` row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// The pinned section; absent on a whole-file row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    /// The recorded blob id, verbatim. Absent on a `lock-refused` row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The color tone: `green` | `red` | `grey`.
    pub color: String,
    /// The stable reason word; absent exactly on green.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The reason's free-text detail, when the color model carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One §2.4 rev citation: a doc the walk read, at the rev it read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkCite {
    /// Workspace-relative path of the cited doc.
    pub path: String,
    /// The document-root rev at read time.
    pub doc_rev: String,
}

/// The answering binary's build identity, carried by a v3 `hello` body.
///
/// An object rather than a bare string so a later fact joins it without
/// re-typing the slot. `build` is the commit sha baked at compile time (the
/// value `mrd --version` prints), or the literal `unknown` — which reaches the
/// wire verbatim: a present-but-unknown identity and an absent one are
/// different facts, and a client's mismatch policy needs both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub build: String,
}

/// Per-kind `info` payloads (v1 §5.2 table). Untagged: the sibling `kind`
/// field discriminates; kinds with no `info` shape simply omit the key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Info {
    Frontmatter {
        keys: Vec<String>,
    },
    Fence {
        info_string: String,
    },
    /// `wikilink` and `embed` share this shape. `heading` and `block` are
    /// mutually exclusive; `block` uses the block-id charset `[A-Za-z0-9-]+`
    /// (one charset, both planes — v2 §2.4).
    Wikilink {
        target: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        heading: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
    },
    Callout {
        r#type: String,
        fold: String,
    },
    Task {
        checked: bool,
        depth: u32,
    },
}

// ---------------------------------------------------------------------------
// v2 §4 responses
// ---------------------------------------------------------------------------

/// A response frame: `id` echoed by value — serialized even when `null` (a frame
/// *containing* the `id` key is a response; one without is a Notification, §3.1
/// frame classification) — plus `ok` and the payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Always serialized; `None` ⇒ `"id":null` (no-id request, bad frame).
    pub id: Option<RequestId>,
    pub ok: bool,
    #[serde(flatten)]
    pub payload: ResponsePayload,
}

/// The v2 frame law, uniform across every worked exchange (§3.2–§10.2):
/// a success payload nests under the `body` key; a failure carries the §8
/// error envelope under the `error` key. `ok` mirrors which arm rides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
// `ErrorBody` carries the flat typed §8 extras across every refusal code; keep
// its value shape directly in the envelope without breaking callers' matches.
#[allow(clippy::large_enum_variant)]
pub enum ResponsePayload {
    Body { body: ResponseBody },
    Error { error: ErrorBody },
}

/// Success bodies per op. Untagged: field shape discriminates on the wire;
/// typed clients match on what they asked for. Variant order is load-bearing
/// for deserialization: a shape-superset variant must precede its subset
/// (Toc before Nodes, Cat before Splice; Read first — `rendered_text` is
/// unique to it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseBody {
    /// § A.11 `sql` reply: the buffered result under the honest-tense
    /// freshness frame. `as_of_fingerprint` is the projection's pin (the
    /// corpus state the rows were computed at); `live` is a post-result
    /// currency pass; `state` ∈ {`FRESH_AT_SAMPLE`, `STALE`, `UNVERIFIED`} —
    /// UNVERIFIED iff `error` is set (a failed query certifies nothing, and
    /// the engine's message rides verbatim for the face's `SQL:` register).
    Sql {
        as_of_fingerprint: String,
        /// A complete base walk supplied this query's entry sync.
        #[serde(default)]
        base_complete: bool,
        /// The post-result currency fingerprint; absent on UNVERIFIED.
        #[serde(skip_serializing_if = "Option::is_none")]
        live: Option<String>,
        state: String,
        /// Upper bound in milliseconds on how far behind the live workspace
        /// the answered rows are (`sql.snapshot.age`): `0` on
        /// `FRESH_AT_SAMPLE`, omitted on `UNVERIFIED`, and omitted on `STALE`
        /// whenever the engine cannot bound the age.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        behind_ms: Option<u64>,
        columns: Vec<SqlCol>,
        rows: Vec<Vec<serde_json::Value>>,
        row_count: u64,
        /// The engine's SQL error, verbatim (plus the OQ1 teaching on
        /// view-DML refusals). `None` = the rows are the answer.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// § A.11.1 the answers over another checkout. Shape-unique in this
    /// untagged enum: no other body carries `worktree_fingerprint`.
    SqlWorktree {
        /// The checkout's fold under its own domain.
        worktree_fingerprint: String,
        /// Members added, changed or absent against the workspace's generation.
        differing: u64,
        /// The difference passes the op's bound; `answers` is then empty.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        over_limit: bool,
        /// One per query, in request order.
        answers: Vec<SqlAnswer>,
    },
    /// § A.13 the lock plane. Shape-unique in this untagged enum: no other
    /// body carries a `pins` key.
    Pins {
        /// The served generation's workspace fingerprint.
        root: Root,
        /// Holder path order, then lock order. Always serialized — a
        /// workspace with no pin answers `[]`, never an absent key.
        pins: Vec<PinRow>,
        /// §12.1 enumerator clause: the markdown the hash domain left out
        /// (the custom-ignore class). Omitted when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        excluded: Vec<String>,
    },
    /// The composed-read reply (v3-only): every fact at one engine snapshot —
    /// `file_rev` + ambient `root` (the atomicity witness), the host-face
    /// addressing table (`toc`, mode toc) or the selected sections
    /// (`sections`, mode sections; `truncated`+`notice` = the partial-read
    /// rule), the `anchors` plane, the `props` frontmatter plane, and
    /// `rendered_text`. `notice` also carries, on both modes, one entry per
    /// stored cross-root link served as written because it does not decode.
    Read {
        path: Path,
        file_rev: NodeRev,
        root: Root,
        /// The FILE's word count — fields over the whole document, `wc -w`
        /// parity. Never the sum of `toc[].words` (those are subtree counts,
        /// so a sum counts each descendant once per ancestor level): the
        /// counting law, wire-contract § A.3.
        words_total: u64,
        /// The heading plane, `toc`-scoped. Mode toc only.
        #[serde(skip_serializing_if = "Option::is_none")]
        toc: Option<Vec<ReadRow>>,
        /// The `^id` anchor plane, `toc`-scoped by the same byte containment
        /// the host applies. Always emitted — empty means "this scope has no
        /// addressable block anchor", never "ask again with a flag".
        /// `serde(default)` keeps decoding tolerant of older recorded frames;
        /// serialization is unconditional.
        #[serde(default)]
        anchors: Vec<ReadAnchor>,
        /// The frontmatter-properties plane (wire-contract § A.3): one row per
        /// top-level key, document order. Document-grain — served by both
        /// modes and never `toc`-scoped (frontmatter belongs to the document,
        /// not to any subtree). Always emitted — empty means "this document
        /// has no top-level frontmatter keys"; `serde(default)` keeps decoding
        /// tolerant of older recorded frames.
        #[serde(default)]
        props: Vec<ReadProp>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sections: Option<Vec<ReadSectionOut>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        /// Entries joined with `; `: the partial-read rule's (unresolved
        /// selectors, collapsed repeats) and one per stored cross-root link
        /// served as written, `line <n>: … left as written — <cause> — …`,
        /// on the toc face too (wire-contract, the composed-read
        /// `unresolved` plane). `None` = nothing to report.
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
        /// The unresolved plane (wire-contract § A.3): one row per failed
        /// section selector, request order — the machine tense of `notice`'s
        /// partial-read entries. A link entry has no row: it is served.
        /// Always emitted — empty means "every selector resolved" (a toc
        /// read trivially so); `serde(default)` keeps decoding tolerant of
        /// older recorded frames.
        #[serde(default)]
        unresolved: Vec<ReadUnresolved>,
        rendered_text: String,
    },
    /// The `check_write` verdict (v3-only). `refuse` absent = the write may
    /// proceed; `repairs` are autofill edits the host folds into the same
    /// atomic write; `forced` echoes overridden warn rule-ids.
    /// `repairs`/`forced` always serialize so the body is never shapeless.
    CheckWrite {
        #[serde(skip_serializing_if = "Option::is_none")]
        refuse: Option<CheckWriteRefuse>,
        repairs: Vec<CheckWriteRepair>,
        forced: Vec<String>,
    },
    /// The `mounts` reply (§ A.5, v3-only): the live mount table at one
    /// derivation, under the config-hash freshness token.
    ///
    /// Shape-unique in this untagged enum: no other body carries a `mounts`
    /// key, so neither direction can capture the other's frame.
    Mounts {
        /// The freshness token: `blake3(config file bytes)[:16]` — the
        /// `file_rev` family (§1 rev sub-laws), opaque and equality-only; the
        /// face caches against it and never parses it. Absent exactly when no
        /// config file exists (state A) — the config plane's own
        /// absent-vs-empty law (schema §2.2) carried to the wire.
        #[serde(skip_serializing_if = "Option::is_none")]
        config_rev: Option<NodeRev>,
        /// The live table, rows in document order.
        mounts: Vec<MountRow>,
    },
    /// § A.10 the walk listing. Shape-unique in this untagged enum: no other
    /// body carries a `revs_read` key, so neither direction can capture the
    /// other's frame.
    Walk {
        /// `up` | `down` — the direction walked, echoed.
        direction: String,
        /// The walked page (page grain, `.md` path). Named `page`, not the
        /// walk plane's `root`: on this wire the body-level `root` key IS the
        /// fingerprint slot (the v3 projection renames it), and a page path
        /// is not a fingerprint.
        page: String,
        /// The depth bound in effect; absent = unbounded.
        #[serde(skip_serializing_if = "Option::is_none")]
        depth_bound: Option<u32>,
        /// BFS order: ascending depth then discovery. Always serialized — a
        /// pinless page walks to `[]`, never an absent key.
        entries: Vec<WalkRow>,
        /// §2.4 honesty citation: the doc revs the listing rests on, path
        /// order. Always serialized.
        revs_read: Vec<WalkCite>,
        /// §12.1 enumerator clause, down walks only: the markdown under the
        /// root the hash domain does NOT hold, so the blast-radius census
        /// names what it left out instead of publishing a partial population
        /// as the whole one. Omitted from the wire when empty, and always on
        /// up walks — up drops nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        excluded: Vec<String>,
    },
    /// v2 §3.2: `proto` in effect, server name, the complete op-name set
    /// (`caps` includes dotted `op.field` strings for field-only amendments),
    /// optional first ambient `root`.
    ///
    /// `storage` is the pinned storage drawer for the hello'd workspace.
    /// Absent on a workspace-less handshake (nothing to pin). An optional
    /// additive field on the frozen shape.
    ///
    /// `workspace` is the canonical root that actually bound — it may differ
    /// from the string the caller declared, because canonicalization rewrites
    /// symlinks and on-disk case, so the caller learns the real root here
    /// rather than assuming its own spelling survived. Absent exactly when
    /// `storage` is.
    ///
    /// `identity` is the answering binary's build identity — v3-only, the one
    /// hello fact about the server process rather than the corpus or the
    /// binding (`proto` cannot separate two builds of one contract, which is
    /// what a deploy check must catch). Populated under a negotiated v3
    /// session only, so the frozen v2 hello body never grows a key.
    Hello {
        proto: u32,
        server: String,
        caps: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        root: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        storage: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        identity: Option<Identity>,
    },
    /// v2 §4.1: the map — header `file_rev` + ambient `root` (the commit-guard
    /// idiom made ambient: read a toc, later pass `if_root`), rows in frozen
    /// node order.
    Toc {
        path: Path,
        file_rev: NodeRev,
        root: Root,
        nodes: Vec<TocNode>,
    },
    /// v2 §4.3: `extract`'s full node inventory, frozen node order.
    Nodes { path: Path, nodes: Vec<Node> },
    /// v2 §4.2: the full span bytes (heading-inclusive) and the rev over
    /// precisely those bytes — the ambient-rev property with zero fine print.
    /// `sec` absent in the request ⇒ `span` is the whole file and the rev IS
    /// the `file_rev` (same family, same width, same bytes — v2 §1).
    Cat {
        span: Span,
        node_rev: NodeRev,
        content: String,
    },
    /// v2 §4.5: location facts only — no rev field exists to return (D-C2, the
    /// mint partition as a type-level fact). `content` rides only when the
    /// request set `content:true`; still no rev.
    Resolve {
        dest: Path,
        span: Span,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    /// The §4.4 SET-form reply (`splice.set`): `armed` is an ARRAY of
    /// per-file armed groups — one [`Armed`] per member, in request order —
    /// under ONE root transition, one `seq`, one receipt fact naming every
    /// file. Ordered before [`ResponseBody::Splice`] in this untagged enum:
    /// the array-vs-object shape of `armed` is the discriminant.
    SpliceSet {
        /// Per-file armed groups, request order.
        armed: Vec<Armed>,
        /// Present iff the request named a receipt and the set hit disk.
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<ReceiptFact>,
        root_before: Root,
        /// Always serialized — `null` on a dry run, as on the single form.
        root_after: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        verdicts: Vec<Verdict>,
    },
    /// v2 §4.4: what the write armed — target identities, rev transitions,
    /// spans after, the receipt fact, the root transition — never delivery
    /// claims (A7). One response shape for every batch, dry included.
    Splice {
        armed: Armed,
        /// Present iff the request named a receipt (§6.1) and the batch hit
        /// disk (a dry run writes none).
        #[serde(skip_serializing_if = "Option::is_none")]
        receipt: Option<ReceiptFact>,
        root_before: Root,
        /// Always serialized — `null` on a dry run (§4.4 worked dry frame),
        /// the one place absence-vs-null is contractual on this shape.
        root_after: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// The rules-as-data surface (§11): shape present from birth, empty
        /// until rule packs land.
        verdicts: Vec<Verdict>,
        /// What the request's `pin` minted. Absent unless the request carried
        /// a pin, so the frozen v2 response bytes are untouched. Boxed: the
        /// fact is wide next to every other response body, and the enum is
        /// passed by value on every reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<Box<PinFact>>,
        /// What the request's `pin.retire` dropped. Absent unless the request
        /// retired a row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin_retired: Option<Box<PinRetired>>,
    },
    /// The birth reply (the `create` op, v3-only): what the birth landed —
    /// the born path, its whole-file rev, and the root transition. Never a
    /// delivery claim (A7), exactly like `splice`.
    ///
    /// Shape-unique in this untagged enum: `file_rev_after` appears on no
    /// other variant, and `armed` (which `Splice` requires) appears on none of
    /// this one — so neither body can capture the other's frame. Pinned by
    /// `crates/wire/tests/contract_v2.rs`.
    Create {
        path: Path,
        /// The born file's whole-file rev — computed from the body, so present
        /// on a dry run too (a fact about the spec, not about the disk).
        file_rev_after: NodeRev,
        root_before: Root,
        /// Always serialized — `null` on a dry run, the same absence-vs-null
        /// contract `splice` carries.
        root_after: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// The §11 rules-as-data surface over the birth's after-state — the
        /// same shape `splice` carries, `[]` on an unarmed workspace.
        verdicts: Vec<Verdict>,
        /// § A.2.1 middleware intents the birth armed. The birth reply has no
        /// `armed` group, so intents ride top-level here — `Some` (possibly
        /// empty) on every non-dry successful birth, absent on dry, exactly
        /// the splice-side law. The engine never marks one delivered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intents: Option<Vec<MwIntent>>,
        /// § A.2.1 keys middleware set on the born file. Top-level for the
        /// same reason `intents` is; absent when middleware set nothing, so
        /// the reply bytes of an unstamped birth stand.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        self_set: Vec<MwSelfSet>,
    },
    /// The death reply (the `remove` op, v3-only): what died — the removed
    /// path, its confirmed whole-file rev, and the root transition. Never a
    /// delivery claim (A7), exactly like `splice` and `create`.
    ///
    /// Shape-unique in this untagged enum: `file_rev_before` appears on no
    /// other variant, and `file_rev_after`/`armed` appear on none of this one.
    Remove {
        path: Path,
        /// The removed file's whole-file rev — the caller's read rev,
        /// re-confirmed live under the flock before the unlink.
        file_rev_before: NodeRev,
        root_before: Root,
        /// Always serialized — `null` on a dry run, the same absence-vs-null
        /// contract `splice` and `create` carry.
        root_after: Option<Root>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dry: Option<bool>,
        /// The §11 rules-as-data surface over the death's before-state.
        verdicts: Vec<Verdict>,
    },
    /// § A.14 batch `replicate` reply (v3-only, cap `replicate.batch`): one
    /// entry per member in request order under ONE root transition and ONE
    /// `seq`. Ordered before [`ResponseBody::Replicate`] in this untagged enum.
    ReplicateBatch {
        files: Vec<ReplicatedFile>,
        root_before: Root,
        root_after: Root,
        /// Absent when every member already stood here: no Delta was made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
    /// § A.14 `replicate` reply (v3-only): the rev transition the peer's bytes
    /// made here. It carries no `verdicts`, which `Create` and `Remove`
    /// require, so in this untagged enum it follows both.
    Replicate {
        path: Path,
        /// Absent on a birth.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_rev_before: Option<NodeRev>,
        file_rev_after: NodeRev,
        root_before: Root,
        root_after: Root,
        /// Absent when these bytes already stood here: no Delta was made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
    /// v2 §4.7: the current root at world grain + `seq`, the monotone
    /// per-workspace batch counter (per-daemon-epoch — a restart resets it;
    /// cross-epoch catchup is diff-by-root, §7.1 laws). `tree_instance`
    /// rides the `sub` ack only (B-01, §4.7): the identity the acked `seq`
    /// is numbered under, minted fresh per ring epoch. The `root` op serves
    /// it absent — that op does not read the ring, so it cannot honestly
    /// name a ring surface.
    Root {
        root: Root,
        seq: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        tree_instance: Option<String>,
        /// Echo of a scoped mint's `scope` (§4.7 desync guard). Absent on the
        /// world mint so the frozen `{root, seq}` body stays byte-identical.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Path>,
        /// Echo of a scoped mint's `scope_bytes`. Absent on the world mint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_bytes: Option<String>,
    },
    /// v2 §4.7/§7.3 replay: the byte-identical Delta objects that were (or
    /// would have been) emitted as live notifications between the two roots —
    /// each batch is a notification frame body ([`DeltaFrame`]), so catchup
    /// consumers and live subscribers parse one shape. There is no second
    /// diff dialect.
    Diff { batches: Vec<DeltaFrame> },
    /// v2 §4.6: the outgoing edge map under the §10.1 staleness triple —
    /// `as_of_root` (the root the answer was computed at), `live_root` (the
    /// root now), `changes_seq` (the Delta counter at `as_of_root`, §7.1
    /// per-daemon-epoch semantics). No lag bounds are promised (§10.1
    /// honest-tense law): `as_of_root ≠ live_root` is a legal frame, never an
    /// error. `files` keys are corpus paths; see [`FileLinks`].
    Links {
        as_of_root: Root,
        live_root: Root,
        changes_seq: u64,
        files: BTreeMap<String, FileLinks>,
        /// §4.6 / §12.1: the markdown under the root the hash domain does NOT
        /// hold, so an enumeration names what it left out instead of publishing
        /// a partial population as the whole one. Filled on the whole-corpus
        /// form only — a NAMED path is served, never excluded — and omitted
        /// from the wire when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        excluded: Vec<String>,
    },
}

/// One file's outgoing edges (v2 §4.6, the app's `resolvedLinks`/
/// `unresolvedLinks` shape): per-edge counts, dangling refs first-class.
/// `resolved` keys are the destination corpus paths; `unresolved` keys are
/// the raw linkpaths as written (no vault file to name). Both maps always
/// serialize — a link-less file is `{}`/`{}`, never absent keys.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileLinks {
    pub resolved: BTreeMap<String, u64>,
    pub unresolved: BTreeMap<String, u64>,
    /// v2 §4.6 — edges that resolved inside a mounted root, keyed by root
    /// name and then by the path inside that root. Two levels, never one
    /// joined `root:path` key: a joined string would collide with any ambient
    /// path that legitimately contains a colon. Omitted when empty, so a
    /// single-root corpus's bytes are unchanged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved_rooted: BTreeMap<String, BTreeMap<String, u64>>,
    /// v2 §4.6 — edges the address plane refused, keyed by the linkpath as
    /// written. Separate from `unresolved`: a dangling link is an ordinary
    /// authoring state; a refused edge means the author believed a mount
    /// relationship that does not hold, or wrote something that is not an
    /// address. Omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refused: BTreeMap<String, RefusedEdge>,
    /// v2 §4.6 (session decision 0034) — WHY an `unresolved` edge is
    /// unresolved, for the subset whose target IS a real file the hash domain
    /// does not carry: the §12.1 rule word (`non-md`, `dot-segment`,
    /// `custom-ignore`).
    ///
    /// ADDITIVE AND SUBSET, both deliberately. `unresolved` keeps every key it
    /// had and `resolved` stays a bool, so the Obsidian mirror (§4.6) is
    /// untouched — this map is read BESIDE the edge, never instead of it. And
    /// a key is present here only when a file is really on disk under the
    /// path the mint resolved — the literal spelling, the `.md` append rule,
    /// or the bare-name fallback over out-of-domain files (case-exact,
    /// deterministic tie-break; ruling 2026-08-14): **a genuine typo carries
    /// no reason**, which is the whole discriminator. Four facts collapsed to
    /// one word before this field existed, leaving an excluded file
    /// indistinguishable from a broken link.
    ///
    /// Reason-beside-verdict is the engine's own idiom (`model::selector`'s
    /// `Color` carries its reason for the same purpose), not an invention.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unresolved_reason: BTreeMap<String, String>,
}

/// One refused edge on the §4.6 map: the colour plane's own verdict,
/// rendered. The `color`/`reason`/`detail` triple is the same vocabulary the
/// walk plane renders (`view::walk::color_tone` / `color_reason` /
/// `color_detail`) — a second spelling here is how a board and a walk start
/// disagreeing about one address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedEdge {
    /// `grey` or `red` — the tone.
    pub color: String,
    /// The reason word behind the tone (`path-unseeable`, `file-not-found`,
    /// `bad-ref`).
    pub reason: String,
    /// What the reason word does not say by itself — absent when it says it
    /// all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The full teaching refusal, verbatim: subject, cause at its grain,
    /// partial state, and a runnable fix.
    pub message: String,
    /// How many times the page wrote this linkpath.
    pub count: u64,
}

/// The armed-fact set for one batch (v2 §4.4): the normative receipt content
/// is exactly this, rendered (§6.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Armed {
    pub path: Path,
    /// The whole-file rev after the batch commits — same family/width as
    /// [`DeltaFile::file_rev_after`] and a subsequent `toc`'s `file_rev`, so a
    /// consumer learns the new file rev without a follow-up `toc`. A latency
    /// fact only; correctness stays the fingerprint/`root_after` world grain.
    /// Absent on a dry run — nothing was written, so the post-write rev does
    /// not exist yet (mirrors `root_after`'s dry-null at file grain).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_rev_after: Option<NodeRev>,
    pub edits: Vec<ArmedEdit>,
    /// Reaction outputs this landed batch armed synchronously. Empty on a dry,
    /// refused, out-of-scope, or never-armed write and omitted to preserve the
    /// pre-reaction response bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectEnvelope>,
    /// § A.2.1 middleware intents this write armed. `Some` — an array,
    /// possibly empty, never absent — on every non-dry successful write
    /// through a door that evaluates middleware; `None` (absent bytes)
    /// elsewhere, so pre-middleware response bytes stand. The engine never
    /// marks an intent delivered; realization is the host's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intents: Option<Vec<MwIntent>>,
    /// § A.2.1 sealed-set members: every OTHER file this write's middleware
    /// committed in the same set — member edits and births, never the
    /// caller's own path, never commit machinery (receipt appends, pin
    /// promotions). Presence law mirrors `intents`: `Some` — possibly
    /// empty, never absent — on every non-dry successful write through a
    /// door that evaluates middleware; `None` elsewhere. Rows repeat the
    /// commit's own Delta facts so a host can put the sealed write's real
    /// cross-file effects on its agent-facing receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<Vec<ArmedSetMember>>,
    /// § A.2.1 keys middleware set on the caller's own file — the fact
    /// `set` never carries. Absent when middleware set nothing there, so
    /// the response bytes of an unstamped write stand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_set: Vec<MwSelfSet>,
}

/// One § A.2.1 sealed-set member row — a cross-file effect of the caller's
/// own write. `path`/`change`/`file_rev_after` are lifted from the commit's
/// Delta row for the file (a committed fact repeated, never re-derived);
/// `rules` names the middleware id(s) whose emits compiled the member,
/// first-touch order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedSetMember {
    pub path: Path,
    pub change: FileChange,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_rev_after: Option<NodeRev>,
    pub rules: Vec<String>,
}

/// One § A.2.1 `self_set` row: a frontmatter key a middleware `set_field`
/// set on the caller's own file. Rows run in evaluation order, keys sorted
/// within a rule, one row per rule and key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MwSelfSet {
    /// The armed middleware id whose `set_field` set the key.
    pub rule_id: String,
    pub key: String,
    /// The key's value in the landed bytes, as the read's props plane
    /// serves it (§ A.6.1 decoded) — always text, a list included.
    pub value: String,
}

/// One § A.2.1 middleware intent — the V1 frozen item shape. Inert data the
/// host realizes; delivery state is intentionally unrepresentable here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MwIntent {
    /// The closed intent kind — V1: `"send"` only.
    pub kind: String,
    /// Seat or channel names, verbatim from the middleware program.
    pub to: Vec<String>,
    /// The message body, verbatim.
    pub body: String,
    /// The armed middleware id that emitted this intent.
    pub rule_id: String,
}

/// One armed edit: target identity echoed in the §2.1 grammar, rev
/// transition, span after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmedEdit {
    pub target: SecRef,
    pub node_rev_before: NodeRev,
    pub node_rev_after: NodeRev,
    pub span_after: Span,
}

/// The receipt fact armed with the batch (v2 §4.4/§6.3): address + the
/// receipt block's own computed node facts. Receipts carry `root_before`
/// only — a receipt cannot contain the root it produces (§6.2, honest limit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiptFact {
    pub path: Path,
    pub anchor: String,
    pub node_rev: NodeRev,
    pub span_after: Span,
}

/// A rules-as-data verdict (v2 §11.1): a typed finding from a loaded rule
/// pack, never a decision (whether an `error` blocks is the host's action
/// mapping, not engine behavior). The field set is `crates/policy`'s
/// `Violation` verbatim, projected into the §2.1 grammar: `hpath` segments
/// carry `{h, n?}`, not bare strings. `budget_exceeded` is a finding in this
/// array (§8), never a wire error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub rule: String,
    pub severity: Severity,
    pub path: Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpath: Option<Vec<HpathSeg>>,
    pub span: Span,
    pub node_rev: NodeRev,
    pub message: String,
}

/// Verdict severity (v2 §11.1): descriptive policy data — how bad, per the
/// pack's convention — never what to do about it. Serialized flat lowercase
/// (`"error"`/`"warn"`/`"info"`). Independent of `policy::Severity` by
/// construction: the serving host projects one to the other, so no
/// wire→policy edge exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warn,
    Info,
}

// ---------------------------------------------------------------------------
// v2 §7 the Delta noun
// ---------------------------------------------------------------------------

/// One live notification frame body: `{"delta":{…}}` (v2 §7.1; events carry
/// no `id`, §3.1 classification). `diff.batches` elements are exactly this
/// shape, byte-identical to the live emission (§7.3 replay ≡ live).
///
/// The reaction plane is an additive sibling of the frozen [`Delta`]. Each
/// envelope owns reaction outputs at one evaluation boundary, so a later
/// schedule consumer can add `wake_at` beside `intents` without reshaping
/// the existing field.
///
/// `effects` postdates frozen v2 and is stripped for a v2 session by the
/// projection, not by `skip_serializing_if` (which skips on an empty value,
/// never on a v2 session). The guarantee is
/// `wire_serve::rev::V2_RESERVED_FIELDS`, the shared append-only table both
/// hosts consult before writing a v2 frame; a new v3-additive field here
/// ships with its row in the same commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaFrame {
    pub delta: Delta,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectEnvelope>,
    /// § A.9 re-scope summary: present exactly when the effective domain
    /// configuration changed in this batch, or the batch tells files an
    /// earlier change admitted. v3-additive
    /// (`V2_RESERVED_FIELDS`), skip-on-`None` so v2 bytes stay identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rescope: Option<Rescope>,
    /// § A.9 overflow marker: file rows past the assembly bound were dropped
    /// and counted. v3-additive, skip-on-`None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow: Option<Overflow>,
    /// § A.14: these bytes were committed on another desk and only landed
    /// here. v3-additive, absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replicated: bool,
}

/// § A.9: one batch's re-scope summary. Membership-only changes collapse
/// into these counts instead of enumerating per file; the consumer's
/// disposition is `resync`'s — re-derive what you watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rescope {
    /// The domain-config file whose change re-scoped the attested set.
    pub cause: Path,
    /// Paths that LEFT the attested set while remaining on disk.
    pub unattested: u64,
    /// Paths that ENTERED the attested set (new-on-disk unknowable at the
    /// set grain during a re-scope — re-read, never guess).
    pub attested: u64,
}

/// § A.9: the frame bounded its own file enumeration before any transport
/// cap could. The enumeration is a sample; this count is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overflow {
    /// File rows dropped at assembly (past `MAX_DELTA_FILES`).
    pub dropped: u64,
}

/// One reaction evaluation's wire envelope: the complete hook outcome;
/// later reaction consumers extend this object additively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectEnvelope {
    /// Intents admitted by the hook's declared capability ceiling.
    pub intents: Vec<Intent>,
    /// Complete intents dropped by the capability ceiling, retained as report
    /// data rather than silently discarded.
    pub narrowed: Vec<Intent>,
    /// Advisory evaluation findings that emitted no intent.
    pub findings: Vec<EffectFinding>,
    /// The declaration's `how:` block, byte-for-byte and uninterpreted.
    pub how: String,
}

/// One armed reaction descriptor. It says only what the evaluation armed;
/// delivery has not happened, so delivery state is intentionally unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub rule_id: String,
    pub seq: u32,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
    /// The canonical receipt address minted before delivery.
    pub receipt: String,
}

/// A named advisory finding from reaction evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EffectFinding {
    /// The predicate exhausted its declared evaluation budget.
    BudgetExceeded {
        rule_id: String,
        steps: u64,
        mem: u64,
    },
    /// The workspace's attested armed law could not be honored, so a reaction the
    /// artifact attests did not run. Reported, never a refusal: everything on the
    /// reaction plane runs after the write has landed, and failing a write on a
    /// reaction's behalf would hand a hook the veto the ruling denies it.
    ///
    /// This is the reaction host's channel onto the one artifact-fault surface
    /// (`policy::armed_law::ArmedFault`); `detail` is that surface's own rendering,
    /// so the operator reads the same words the door refuses with.
    ArmedFault {
        /// The armed id the fault is about — absent when the fault is about the
        /// artifact itself rather than any one rule.
        #[serde(skip_serializing_if = "Option::is_none")]
        rule_id: Option<String>,
        /// The operator-facing teaching text.
        detail: String,
    },
}

/// The fifth wire noun (v2 §7.1): one Delta = one batch = one root advance.
/// `seq` is the monotone per-workspace batch counter, per-daemon-epoch — a
/// daemon restart resets it (no counter survives on disk, §14), so `from_seq`
/// catchup is valid only within one epoch and cross-epoch catchup is
/// diff-by-root (§4.7), the root being the only restart-durable handle.
/// External changes carry `actor`/`now` absent — the engine never invents
/// identity or time it wasn't given (§9). The grain is exactly
/// [`DeltaNode`] (v2 §7.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub seq: u64,
    pub root_before: Root,
    pub root_after: Root,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
    pub files: Vec<DeltaFile>,
}

/// One changed file in a Delta (v2 §7.1): change class, rev transition
/// (`file_rev_before` absent on `created`, `file_rev_after` absent on
/// `deleted`), node-grain entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaFile {
    pub path: Path,
    pub change: FileChange,
    /// `renamed` carries the origin path (v2 §7.1 law).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_path: Option<Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_rev_before: Option<NodeRev>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_rev_after: Option<NodeRev>,
    pub nodes: Vec<DeltaNode>,
}

/// §7.1: `change ∈ {created, modified, deleted, renamed, unattested}`.
/// `unattested` (§ A.9, v3-only) says the file LEFT THE ATTESTED SET while
/// its bytes remain on disk — `deleted` claims the path is gone from disk,
/// nothing else. A frozen v2 session receives `unattested` demoted to
/// `deleted` (v2 keeps its birth vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Created,
    Modified,
    Deleted,
    Renamed,
    Unattested,
}

/// One node-grain change entry (v2 §7.1/§7.2): identity echoed in the §2.1
/// grammar (flattened [`SecRef`] — same vocabulary as toc rows and armed
/// facts: one projection, three tenses), rev transition, span after. Entries
/// name the deepest section containing each changed byte range — ancestor
/// revs change implicitly and are re-readable via `toc`, never duplicated
/// into the delta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaNode {
    #[serde(flatten)]
    pub target: SecRef,
    pub change: NodeChange,
    /// Absent on `added` (v2 §7.1 worked anchor entry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_rev_before: Option<NodeRev>,
    /// Absent on `removed` (no post-state exists to hash).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_rev_after: Option<NodeRev>,
    /// Absent on `removed` (no post-state span exists).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_after: Option<Span>,
}

/// §7.1: `change ∈ {added, edited, removed, anchored}`.
/// `anchored` (v3-only) says the node moved SOLELY by gaining an anchor id —
/// it was attested to, not rewritten; `edited` claims content changed, which
/// a mint did not. A frozen v2 session receives `anchored` demoted to
/// `edited` (v2 keeps its birth vocabulary), the same tense-preserving
/// demotion [`FileChange::Unattested`] takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeChange {
    Added,
    Edited,
    Anchored,
    Removed,
}

// ---------------------------------------------------------------------------
// v2 §8 error taxonomy — six recovery classes
// ---------------------------------------------------------------------------

/// The closed six-class recovery enum (v2 §8). Every error frame carries one;
/// a client that doesn't recognize a `code` dispatches on `recovery` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    /// Your request is wrong; change it.
    Fix,
    /// The world outside the workspace is wrong.
    Env,
    /// Your picture of one node is stale; re-read one thing.
    Refresh,
    /// Transient; the same request may succeed.
    Retry,
    /// Your picture of the world is stale; re-plan.
    Resync,
    /// The channel itself is broken.
    Respawn,
}

/// Error codes (v2 §8 table; flat lowercase `snake_case` on the wire). Each
/// code is statically bound to exactly one recovery class —
/// [`ErrorCode::recovery`] is that binding, verbatim from the frozen table.
/// Clients treat unrecognized codes as `recovery`-dispatched. v1 `not_found`
/// is retired (split `file_not_found`/`ref_not_found`) — its string no longer
/// parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadFrame,
    BadRequest,
    UnknownOp,
    UnsupportedProto,
    BadPath,
    /// v2 §8/§4.4: guard-passed zero occurrences of `old` in the target.
    NoMatch,
    /// v2 §8/§4.4: `old` occurs 2+ times. Extras: `matches` (the count) —
    /// add context bytes to `old`.
    NotUnique,
    /// v2 §8/§4.4: an identity does not survive the post-apply reparse. Extras:
    /// `family` (which of the two §4.4 families), plus `lost` + optional
    /// `cause` on `containment_lost`, or `target` on `target_identity`.
    WouldCorrupt,
    /// v2 §8: the world outside the workspace — the file is gone. Echoes
    /// `path`.
    FileNotFound,
    /// v2 §8: I/O failure with its `cause`.
    IoError,
    InvalidUtf8,
    /// v2 §8/§11.3: a corpus-class capability (one that needs the resident
    /// corpus index) requested of an engine that has none — refused loud at
    /// admission. **RETIRED, unmintable** (hosts ruling, §3.3, 2026-08-06):
    /// with the stdio sidecar host deleted, every wire door is daemon-backed
    /// and the resident index is always reachable, so nothing mints this code.
    DaemonOnly,
    Internal,
    CasMismatch,
    /// v2 §8: the name dangles — refresh one thing. Extras: `stage` (1 =
    /// vault-namespace miss, no `dest`; 2 = subpath miss, `dest` present).
    RefNotFound,
    /// v2 §8: the strict plane refuses to pick where the walk would silently
    /// choose. Extras: `candidates` (§2.1 refs naming each target exactly).
    AmbiguousRef,
    /// v2 §8/§5.1: a failed world guard (`if_root`) — the plan is invalid,
    /// not one node's picture. Extras: `expected`/`actual` (roots).
    ///
    /// `changed` is STRUCK (§18 row 2; U25 implemented-absent). It was
    /// contracted and minted by NOTHING: the world
    /// guard holds two opaque roots and a merkle root is not invertible, so the
    /// door cannot name the files that drifted. `recovery: resync` already
    /// instructs the full re-read that is the set's only honest recovery.
    RootMismatch,
    /// v2 §4.7: a root range outside the retained history — full resync; the
    /// root is the only restart-durable handle. No extras.
    RootUnknown,
    /// §5.7/§12.3 (v3 scoped-guard family, amended 2026-08-15): the held
    /// token's hash-law family is KNOWN RETIRED — the premise did not move,
    /// the LAW moved, so this is never `fingerprint_mismatch`. Resync:
    /// re-mint at the same scope, re-plan once. Message:
    /// [`version_retired_teaching`].
    FingerprintVersionRetired,
    /// §5.7/§12.3 (v3 scoped-guard family, amended 2026-08-15): the held
    /// token's family is UNKNOWN and newer than the serving law — distinct
    /// from retired, because "your token is past my law" and "the law moved
    /// past your token" demand different acts. Resync. Message:
    /// [`version_unsupported_teaching`].
    FingerprintVersionUnsupported,
    /// §5.5/§8.2 (scoped-guard family, amended 2026-08-15): the write carries
    /// premises and some caller-authored target has none whose scope is
    /// ancestor-or-self of it. Distinct from `guard_required` (NO premise at
    /// all — A.1). Extras: `path` + `uncovered` (the uncovered target set,
    /// display form) + `message` (§8.2 register text). Fix class — add a
    /// premise at each uncovered target's file or an ancestor.
    ScopeDoesNotCover,
    /// §5.6/§5.7 (scoped-guard family, amended 2026-08-15): the premise
    /// cannot be evaluated at that path — it escapes the workspace, names a
    /// file/dir kind conflict with an existing entry, or is not encodable.
    /// Lawful absence is NEVER this error (it mints the reserved value
    /// `absent`). Extras: `scope` + `message`. Fix class — fix the path.
    ScopeUnresolved,
    /// v2 §8: transient lock contention — same request may succeed.
    LockTimeout,
    /// v2 §10.2: a `require_root` demand the current world does not meet —
    /// retry class (retryable, never silent). Extras: `required` (the
    /// demanded root) + `as_of_root`/`live_root` (the world as sampled).
    StaleView,
    /// The armed law cannot be honored — an attested index is absent on a
    /// once-armed workspace, is corrupt/unparseable, or an armed convention
    /// cannot load or evaluate. The door fails closed, bytes never land.
    /// Extras: `path` (the index page) + `message`. Env class — the
    /// workspace's own armed state is broken, not one request.
    ConventionFault,
    /// An armed convention's live evidence rev no longer equals its pinned
    /// armed rev. Extras: `expected` (`armed_rev`) + `actual` (`report_rev`).
    /// Refresh class — re-arm at the live rev, or revert the law.
    ArmedDrift,
    /// A one-sided file↔index change stops at the door: an ordinary write to
    /// the engine-managed attested index or a direct edit of an armed
    /// convention's `CHECK.md` is refused — the two sides must move through
    /// the one-act arming path, `--truth`, or realise. Extras: `path` +
    /// `message`. Fix class — arm properly, or `--force`.
    BindingBreak,
    /// Deletion or rename of the attested index or the once-armed marker is
    /// refused. A structural guard on the enforcement substrate — not
    /// force-escapable (a silent disarm by deleting the marker is the attack
    /// this defeats). Extras: `path` + `message`. Fix class.
    IndexIntegrity,
    /// TOCTOU refusal: the splice target's live disk bytes no longer equal
    /// the bytes the sealed batch validated against — an out-of-band writer
    /// landed between validate and commit; refusing beats blind-splicing
    /// validated spans into drifted bytes. Extras: `path` + `message`.
    /// Refresh class — re-read the file and re-plan the batch.
    WriteConflict,
    /// Another cooperating meridian writer holds the workspace write lock
    /// (`.meridian/write.lock`), or a retired SQL instance awaits recovery
    /// after required-policy restoration failed (§ A.11).
    /// The choke-point refuses fast, never queues. Extras: `message`. Retry class.
    WorkspaceBusy,
    /// A cooperating actor moved the workspace's serving state while the
    /// request was in flight: the idle reaper reclaimed the warm engine
    /// between warm and serve, or a domain member the walk listed was
    /// deleted before its stat/read. Benign by construction — the same
    /// request re-derives from the current world. Extras: `path` (the
    /// vanished member, when one is named) + `message`. Retry class.
    CorpusRace,
    /// The workspace has no resident engine and the drawer rebuild is
    /// running in the background (§3.2 cold-read law): a cold whole-corpus
    /// build never blocks the read door, so corpus-scoped ops answer this
    /// refusal in milliseconds while the drawer warms. Extras: `message`.
    /// Retry class — the same request serves once the rebuild lands.
    CorpusWarming,
    /// A `splice.pin` whose proof fails the live compare — a real session
    /// actor pinned without carrying its read's `fingerprint`, or the
    /// supplied token does not match the target's live bytes (with no stale
    /// `sec_rev` to tell a moved world apart — that split is
    /// `write_conflict`). You cannot attest content that was never in your
    /// context. Extras: `path` + `message`. Fix class — read the exact
    /// selector in a sections read, carry the served `fingerprint`, pin
    /// again. The bare CLI (`actor` absent) may pin proofless and never
    /// raises the absence arm; a token it does supply is still compared.
    PinProofRequired,
    /// The `splice.pin` target page or selector does not exist, so there is
    /// nothing to fingerprint — a pin over an unresolvable address would mint
    /// a dangling claim; refusing at mint time is the honest door. Extras:
    /// `path` + `message`. Fix class.
    PinTargetMissing,
    /// A wire-origin write that changes existing content carried no
    /// fingerprint and no `force`. Extras: `path` + `message` (names the
    /// grain and the runnable command that mints the token). Fix class —
    /// send the token, or `force`. The CLI in-process door is exempt
    /// (local-operator trust) and never raises it. One further minter, its
    /// own law (§ A.3 remove door): a `remove` with no `if_file_rev` refuses
    /// this code from EVERY origin — deletion has no recovery, so the
    /// remove-what-you-read token is a precondition of the op, in-process
    /// callers included, and no `force` alternative exists there.
    GuardRequired,
    /// § A.3 remove door: the record still has inbound references — removing
    /// it would strand them dangling. Extras: `path` + `message` +
    /// `referrers` (every referring file with its edge kind and count). Fix
    /// class — unlink or retarget each named edge, then resend. Never
    /// force-escapable: the op has no `force` field.
    RemoveRefused,
    /// The machine's mount table failed to re-derive after the binding file
    /// (`~/MERIDIAN.md`) changed — duplicate names/paths/vault names, nested
    /// mounts, or the closed-schema refusals (§ A.5). The `mounts` op refuses
    /// rather than serving the previous table as current. Extras: `path` (the
    /// binding file) + `message` (names the offending entry, Law A-3c). Env
    /// class — the binding file is an environment fact the caller must change.
    MountTableInvalid,
    /// § A.10: an in-snapshot cycle in the pin graph reachable from the walk
    /// root — the listing cannot terminate honestly, so the op refuses and
    /// names the loop. Extras: `message` (the page loop). Env class — the
    /// workspace's own pin graph is broken, not one request.
    WalkCycle,
}

impl ErrorCode {
    /// The static code→class binding, v2 §8 verbatim — including the two
    /// declared rebinds (`unsupported_proto` fix→`respawn`: a protocol
    /// mismatch is a channel property; `root_mismatch` refresh→`resync`: a
    /// failed world guard invalidates the plan, not one node's picture) and
    /// `bad_id` absent (folded into `bad_request` + `id:null`/`id_raw`,
    /// v2 §3.1).
    #[must_use]
    pub const fn recovery(self) -> Recovery {
        match self {
            ErrorCode::BadRequest
            | ErrorCode::UnknownOp
            | ErrorCode::BadPath
            | ErrorCode::NoMatch
            | ErrorCode::NotUnique
            | ErrorCode::WouldCorrupt
            | ErrorCode::AmbiguousRef
            | ErrorCode::BindingBreak
            | ErrorCode::IndexIntegrity
            | ErrorCode::PinProofRequired
            | ErrorCode::PinTargetMissing
            | ErrorCode::GuardRequired
            | ErrorCode::RemoveRefused
            | ErrorCode::ScopeDoesNotCover
            | ErrorCode::ScopeUnresolved => Recovery::Fix,
            ErrorCode::FileNotFound
            | ErrorCode::IoError
            | ErrorCode::InvalidUtf8
            | ErrorCode::DaemonOnly
            | ErrorCode::ConventionFault
            | ErrorCode::MountTableInvalid
            | ErrorCode::WalkCycle => Recovery::Env,
            ErrorCode::CasMismatch
            | ErrorCode::RefNotFound
            | ErrorCode::ArmedDrift
            | ErrorCode::WriteConflict => Recovery::Refresh,
            ErrorCode::LockTimeout
            | ErrorCode::StaleView
            | ErrorCode::WorkspaceBusy
            | ErrorCode::CorpusRace
            | ErrorCode::CorpusWarming => Recovery::Retry,
            ErrorCode::RootMismatch
            | ErrorCode::RootUnknown
            | ErrorCode::FingerprintVersionRetired
            | ErrorCode::FingerprintVersionUnsupported => Recovery::Resync,
            ErrorCode::BadFrame | ErrorCode::UnsupportedProto | ErrorCode::Internal => {
                Recovery::Respawn
            }
        }
    }
}

/// The §8.2 register-law teaching for `fingerprint_version_retired` —
/// Appendix C of the fingerprint-grain merged plan (k3's F-12 redrafted
/// form) byte-for-byte, `<scope>` filled. Reason first, fitted remedy,
/// never session rules.
#[must_use]
pub fn version_retired_teaching(scope: &str) -> String {
    format!(
        "this token was minted under a retired hash law. The premise did not \
         move — the law did. Re-mint at the same scope (fingerprint{{scope: \
         \"{scope}\"}}) and re-plan once."
    )
}

/// The §8.2 register-law teaching for `fingerprint_version_unsupported`
/// (drafted at §8.2 — Appendix C carried no text for it; recorded there,
/// not slipped in), `<scope>` filled.
#[must_use]
pub fn version_unsupported_teaching(scope: &str) -> String {
    format!(
        "this token was minted under a hash law this engine does not know — \
         the token is newer than the law being served. Re-mint at the same \
         scope (fingerprint{{scope: \"{scope}\"}}) to proceed under the \
         serving law; to keep the newer tokens, upgrade the engine, not the \
         token."
    )
}

/// The §8.2 register-law teaching for a SCOPED `fingerprint_mismatch` —
/// Appendix C (k3's F-12 redrafted form) byte-for-byte, slots filled. The
/// root-premise mismatch never uses this: its refusal stays byte-identical
/// to v2 (§5.1).
#[must_use]
pub fn scoped_mismatch_teaching(scope: &str, expected: &str, actual: &str) -> String {
    format!(
        "the premise at {scope} moved — expected {expected}, live is {actual}. \
         Re-read under {scope} and re-plan. This refusal is about this premise \
         only; it says nothing about what else was or was not checked."
    )
}

/// The §8.2 register-law teaching for a token premise at a node-less scope —
/// `scope_does_not_cover`, §5.7's amended arm (dogfood break #6). From
/// `(token, absent)` the engine cannot tell a post-mint removal from a pairing
/// that never held, so the text names both worlds and narrates neither; the
/// mint remedy serves both, so the recovery terminates either way.
#[must_use]
pub fn token_at_absent_scope_teaching(scope: &str) -> String {
    format!(
        "the premise at {scope} holds a token, but no node lives at {scope} — \
         a token premise cannot hold where there is no node (a node-less \
         scope's one lawful premise is \"absent\", §5.6), so this premise \
         covers nothing. Whether a node was removed since your mint or \
         {scope} never held one, this refusal does not say — it cannot know. \
         Mint at the scope (fingerprint{{scope: \"{scope}\"}}) to see what it \
         holds now — a lawful empty scope answers \"absent\" — or fix {scope} \
         if the token was minted elsewhere; then re-plan."
    )
}

/// The §8.2 register-law teaching for `scope_does_not_cover` — `uncovered`
/// pre-joined in display form, `dir` the first uncovered target's parent (the
/// fitted mint example).
#[must_use]
pub fn scope_does_not_cover_teaching(uncovered: &str, dir: &str) -> String {
    format!(
        "this write touches {uncovered} and no premise covers them — a \
         premise must cover what it guards. Add a premise at each listed \
         target's file or an ancestor (mint: fingerprint{{scope: \"{dir}\"}}); \
         premises beyond the cover are legal and also checked."
    )
}

/// The §8.2 register-law teaching for `scope_unresolved` — the premise
/// cannot be evaluated at that path; lawful absence is never this error.
#[must_use]
pub fn scope_unresolved_teaching(scope: &str) -> String {
    format!(
        "{scope} cannot hold a token — it escapes the workspace, names a \
         file/dir kind conflict with an existing entry, or is not encodable. \
         A lawful path that simply has no node mints \"absent\" — that is a \
         legal premise, not this error."
    )
}

/// The B-01 register-law teaching for a `sub` that anchors by number alone
/// (`from_seq` without `tree_instance`) — `bad_request`, the
/// upgrade-required refusal (§4.7). Reason first, fitted remedy.
#[must_use]
pub fn sub_upgrade_teaching() -> &'static str {
    "this sub anchors by number alone — from_seq without tree_instance — \
     and seq numbers are per tree instance, so a bare number can anchor on \
     the wrong epoch. A resumption cursor carries tree_instance and \
     from_seq together; every sub ack teaches tree_instance. Upgrade the \
     client to carry both; to start without a cursor, send sub with \
     neither field and anchor live at the acked tip."
}

/// The B-01 register-law teaching for half a cursor (`tree_instance`
/// without `from_seq`) — `bad_request` (§4.7).
#[must_use]
pub fn sub_half_cursor_teaching() -> &'static str {
    "this sub carries tree_instance without from_seq — half a cursor names \
     no position. Send both to resume, or neither to anchor live at the \
     acked tip."
}

/// The §8.2 register-law teaching for an un-negotiated guard-family field
/// (`scope` / `guards` / `scope_bytes` on a session that did not take
/// `scoped-guards`). `<field>` filled.
#[must_use]
pub fn unnegotiated_family_teaching(field: &str) -> String {
    format!(
        "this session did not negotiate scoped-guards, so {field} cannot ride \
         this request. Reconnect and negotiate the scoped-guards cap in hello, \
         or drop the field — the v2 forms (root if_fingerprint, if_node_rev) \
         are fully served without it."
    )
}

/// The §8.2 register-law teaching for a broken premise pair. `detail` is
/// one of the three named faults (no fingerprint; both spellings; sugar
/// `scope` without `if_fingerprint`).
#[must_use]
pub fn broken_premise_pair_teaching(detail: &str) -> String {
    format!(
        "{detail}. A premise is a token plus at most ONE scope spelling — \
         the token is required, the spelling is not: a bare {{fingerprint}} \
         is the legal root premise. To scope a premise, mint the pair \
         together (fingerprint{{scope: \"<scope>\"}}) and send both; to \
         guard the world, send the token alone."
    )
}

/// The §8.2 register-law teaching for both mint spellings on one
/// `fingerprint` request (bounce-2 closure).
#[must_use]
pub fn mint_pair_teaching() -> &'static str {
    "this mint names its node twice — scope and scope_bytes in one \
     fingerprint request. A mint names ONE node: keep the one spelling \
     that names your path (scope for UTF-8 names, scope_bytes for raw \
     bytes) and re-send; both absent mints the root."
}

/// The §8.2 register-law teaching for a malformed premise VALUE (§5.7,
/// dogfood break #7) — neither the reserved `absent` nor a grammatical
/// `Root`-family token. The raw bytes ride debug-quoted so damage the prose
/// renders invisible (one leading space, the measured case) shows as a
/// byte; the world was not compared. `None` scope is the world premise.
#[must_use]
pub fn malformed_premise_value_teaching(scope: Option<&str>, raw: &str) -> String {
    let (premise, mint) = match scope {
        Some(s) => (
            format!("the premise at {s}"),
            format!("fingerprint{{scope: \"{s}\"}}"),
        ),
        None => ("the world premise".to_owned(), "fingerprint{}".to_owned()),
    };
    format!(
        "{premise} holds {raw:?}, which is not a premise token — a premise \
         holds an engine-minted b3…:<64-hex> token or the reserved \
         \"absent\", and the quoted spelling shows every byte, whitespace \
         included. The world was NOT compared: fix the spelling, not the \
         plan. Paste the token exactly as the engine served it, or re-mint \
         it ({mint}, §4.7) and send that."
    )
}

/// The §8.2 register-law teaching for a malformed script ENTRY PIN
/// (§ A.7's malformed arm; dogfood break #7, script door) — not a
/// grammatical `Root`-family token. Unlike a §5.4 premise value, the entry
/// pin never admits the reserved `absent`: a script evaluates against the
/// world that exists. The raw bytes ride debug-quoted so damage the prose
/// renders invisible (one leading space, the measured case) shows as a
/// byte; the world was not compared.
#[must_use]
pub fn malformed_entry_pin_teaching(raw: &str) -> String {
    format!(
        "the script entry pin holds {raw:?}, which is not an entry \
         fingerprint — the pin holds an engine-minted b3…:<64-hex> token, \
         and the quoted spelling shows every byte, whitespace included. The \
         world was NOT compared: fix the spelling, not the plan. Paste the \
         entry fingerprint exactly as the engine served it, or re-mint it \
         (fingerprint{{}}, §4.7) and send that. The reserved \"absent\" is \
         premise vocabulary (§5.6, guards[]), never an entry pin — a script \
         evaluates against the world that exists."
    )
}

/// The §8.2 register-law teaching for a guard-family field on an
/// unguarded door (`run`, script-with-effects).
#[must_use]
pub fn effects_door_teaching(field: &str) -> String {
    format!(
        "{field} was supplied on an unguarded door: run and script-with-effects \
         hold no premise — a guard here would promise what execution cannot \
         keep (no-guard ruling). Drop the guard fields; to guard content \
         writes, use splice, or script without effects (its commit premise is \
         the engine-computed touch set)."
    )
}

/// The B-01 register-law teaching for a dead-instance cursor —
/// `root_unknown`, the cursor family (§5.7): the numbering died with its
/// tree instance; sequence was never consulted.
#[must_use]
pub fn sub_dead_instance_teaching(held: &str, live: &str) -> String {
    format!(
        "this cursor was numbered under tree instance {held}, and the \
         serving tree is instance {live} — the numbering died with its \
         instance (a daemon restart or an idle reap), so the sequence was \
         not consulted. Catch up by diff-by-root (§7.1), then subscribe \
         live to mint a fresh cursor."
    )
}

/// One inbound reference blocking a `remove` (§ A.3 remove door): the
/// referring file, its edge kind, and how many edges it holds. Rows are
/// path-lex sorted, then kind, then key — a deterministic unlink worklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Referrer {
    /// The referring file's corpus path.
    pub path: String,
    pub kind: ReferrerKind,
    /// The top-level frontmatter key whose value holds the links — present on
    /// a [`ReferrerKind::Frontmatter`] row alone, absent from the JSON
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// How many edges of this kind the file holds toward the record.
    pub count: u64,
}

/// The closed edge-kind vocabulary of the remove door's referential guard:
/// the corpus link plane's two kinds, the ambient `meridian-lock` pin plane
/// (the walk plane's Down direction), and wikilinks inside frontmatter
/// values. Cross-root inbound pins are a stated limit of the guard (§ A.3),
/// not a kind. `Ord` follows declaration order and is the refusal's
/// within-file sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferrerKind {
    Wikilink,
    Embed,
    Pin,
    Frontmatter,
}

/// The two §4.4 `would_corrupt` families — which identity does not survive the
/// post-apply reparse. One code, two families: the caller dispatches on this
/// rather than probing which extras a refusal happens to carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WouldCorruptFamily {
    /// A section byte-disjoint from every edit no longer resolves. Extras:
    /// `lost` (always) + `cause` (when the lost sections share one).
    ContainmentLost,
    /// The edit's own target no longer resolves, so its armed facts are
    /// unrepresentable. Extra: `target`.
    TargetIdentity,
    /// The edit wrote past the span it named: some of its bytes land outside
    /// the target's post-batch span, so that node never receives them, its
    /// `node_rev` cannot move, and a caller's `if_node_rev` would guard a
    /// constant. Reachable through every write scope AND through `match`, so
    /// the family is keyed on this mechanism rather than on the `at:` scope.
    /// Extra: `target`.
    TransitionUnrepresentable,
}

/// v2 §8: the error envelope — a nested object under the response's `error`
/// key: `code` + the required closed `recovery` class + optional human
/// `message` + code-specific extras beside them (never nested further).
/// Serde-only constraint (no `serde_json::Value` grab-bag) makes the extras
/// typed options — absent unless their code sets them. Construct via
/// [`ErrorBody::new`] to get the §8 binding by construction; `recovery` being
/// non-optional is the type-level "no error frame without it".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub recovery: Recovery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// `bad_path` / `file_not_found`: the offending/requested path, echoed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Path>,
    /// `unsupported_proto`: protos this server speaks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported: Option<Vec<u32>>,
    /// The pinned vs current comparison token — `cas_mismatch`: node revs;
    /// `root_mismatch`: full-width roots. One wire key per the frozen §8
    /// table; `code` discriminates the grain (both tokens are opaque,
    /// equality-only — the newtype names the slot, not the algebra).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<NodeRev>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<NodeRev>,
    /// `stale_view` (§10.2): the root the request demanded via `require_root`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Root>,
    /// `stale_view` (§10.2): the root the answer would have been computed at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of_root: Option<Root>,
    /// `stale_view` (§10.2): the root now, as sampled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_root: Option<Root>,
    /// `ref_not_found`: the failing walk stage (1 or 2), observable in every
    /// transcript (v2 §4.5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<u32>,
    /// `ref_not_found` stage 2: `dest` rides every stage-2 outcome, success or
    /// failure (v2 §4.5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dest: Option<Path>,
    /// `ambiguous_ref`: each candidate named exactly in the §2.1 mint grammar
    /// (occurrence index or anchor) — a ref-carrying surface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<SecRef>>,
    /// `bad_request` on `extract` (D-C5, v2 §4.3): the unknown `kinds` values,
    /// echoed loud.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_kinds: Option<Vec<String>>,
    /// `bad_request` on a non-conforming raw `id` lexeme (B2 law, v2 §3.1):
    /// the offending lexeme verbatim, beside `id:null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_raw: Option<String>,
    /// `no_match` (0) / `not_unique` (2+): the occurrence count of `old` in
    /// the target's full span bytes (v2 §5.2 worked frames).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<u32>,
    /// `would_corrupt`: which of the two §4.4 families this refusal is. A
    /// caller dispatches on this, never on which extras happen to be present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<WouldCorruptFamily>,
    /// `would_corrupt{containment_lost}`: the hpaths the post-apply parse would
    /// lose (v2 §4.4 batch laws) — identities in the §2.1 grammar's segments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost: Option<Vec<Vec<HpathSeg>>>,
    /// `would_corrupt{target_identity}`: the offending edit's own target, which
    /// no longer resolves after the reparse (a ref-carrying surface).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<SecRef>,
    /// `io_error`: the underlying cause, carried (v2 §8).
    /// `would_corrupt{containment_lost}`: the MEASURED cause token —
    /// `heading_destroyed` or `reparented` (v2 §4.4) — absent when the lost
    /// sections do not share one cause. `code` (plus `family`) discriminates
    /// the grain, as it does for `expected`/`actual`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// `bad_request` on non-disjoint batch targets (v2 §4.4): the offending
    /// targets echoed in the §2.1 grammar (a ref-carrying surface).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap: Option<Vec<SecRef>>,
    /// `cas_mismatch` (v3-additive): which rung of the mismatch-recovery ladder
    /// this refusal reached — `1` change diff, `2` new content + new
    /// fingerprint, `3` the bare mismatch floor. The discriminant lets a caller
    /// dispatch on richness without probing which extras happen to be present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rung: Option<u32>,
    /// `cas_mismatch` rung 1: the change from the caller's own pinned picture to
    /// the node's current bytes — a unified line diff for section bodies, ops
    /// form for frontmatter. Scoped to the target the caller addressed and
    /// capped by size; a caller applies it and resends without a re-read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// `cas_mismatch` rung 2: the targeted node's current bytes, whole. The
    /// ETag-412-with-body shape — sent when no diff is computable or the diff
    /// exceeded its cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_content: Option<String>,
    /// `cas_mismatch` rungs 1–2: the token to resend with. It rides whichever
    /// rung carries recoverable content, because that is the rung the caller
    /// resends from — a rung that made the read unnecessary must not send them
    /// back for the token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_fingerprint: Option<NodeRev>,
    /// `remove_refused` (§ A.3 remove door): every referring file with its
    /// edge kind and count, path-lex sorted — the caller's unlink worklist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referrers: Option<Vec<Referrer>>,
    /// `fingerprint_mismatch` on a SCOPED premise, and `scope_unresolved`
    /// (§5.7, scoped-guard family): the premise's scope, workspace-relative.
    /// A root-premise mismatch omits it — the bare `if_fingerprint` refusal
    /// stays byte-identical to v2 (§5.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `scope_does_not_cover` (§5.5): the uncovered caller-authored target
    /// set, display form, batch order — the §8.2 text names the same set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncovered: Option<Vec<String>>,
    /// `cas_mismatch` on batch `replicate` (§ A.14, v3-additive): every batch
    /// member's live state in request order so a caller classifies landed vs
    /// retryable vs diverged members in one round-trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<CasMemberState>>,
}

/// One member of a § A.14 batch `replicate` request (`replicate.batch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicateFile {
    pub path: Path,
    /// The whole file, verbatim.
    pub body: String,
    /// The file rev the writing desk's engine answered for `body`.
    pub rev: NodeRev,
    /// The rev the writing desk's commit replaced; exactly one of this and
    /// `if_absent`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_file_rev: Option<NodeRev>,
    /// `true`: the writing desk's commit was the file's birth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_absent: Option<bool>,
}

/// One member outcome of a § A.14 batch `replicate` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicatedFile {
    pub path: Path,
    /// Absent on a birth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_rev_before: Option<NodeRev>,
    pub file_rev_after: NodeRev,
}

/// Per-member live state on a § A.14 batch `cas_mismatch` refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasMemberState {
    pub path: Path,
    /// The member's `if_file_rev`, or [`ABSENT_REV`] (`"af1349b9f5f9a1a6"`) on
    /// a birth.
    pub expected: NodeRev,
    /// The live 16-hex file rev, [`ABSENT_REV`] (`"af1349b9f5f9a1a6"`) when no
    /// file stands there, or `None` when the path could not be read as UTF-8 or
    /// is not a regular file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<NodeRev>,
}

impl ErrorBody {
    /// An envelope for `code` with the §8-bound recovery class and no extras.
    #[must_use]
    pub fn new(code: ErrorCode) -> Self {
        ErrorBody {
            code,
            recovery: code.recovery(),
            message: None,
            path: None,
            supported: None,
            expected: None,
            actual: None,
            required: None,
            as_of_root: None,
            live_root: None,
            stage: None,
            dest: None,
            candidates: None,
            unknown_kinds: None,
            id_raw: None,
            matches: None,
            family: None,
            lost: None,
            target: None,
            cause: None,
            overlap: None,
            rung: None,
            diff: None,
            new_content: None,
            new_fingerprint: None,
            referrers: None,
            scope: None,
            uncovered: None,
            files: None,
        }
    }

    /// Whether this refusal is the create door's CAS — the path a birth named
    /// is already occupied, which a fill-if-absent caller treats as an outcome
    /// rather than a fault.
    ///
    /// `cas_mismatch` is NOT unique to occupancy: the same code spells the
    /// create-CAS (`expected` = [`ABSENT_REV`]), the drift/remove-CAS
    /// (`expected` = the caller's own read rev) and the splice verdict. Keying
    /// on the code alone reads a drift refusal — "the file moved under your
    /// plan", the genuinely dangerous one — as a benign already-exists. So the
    /// discriminator is the `expected` field, and it lives here once because
    /// three consumers plus the Go daemon need the same answer.
    ///
    /// Deliberately narrow: the guard plane's `AlreadyBorn` is a benign
    /// already-exists too, but it is a splice-path refusal carrying NO
    /// `expected`, so it reads false here. That is fail-closed on a frame the
    /// create door never mints — an error, never a silent "it was already
    /// there".
    #[must_use]
    pub fn is_path_occupied(&self) -> bool {
        self.code == ErrorCode::CasMismatch
            && self.expected.as_ref().is_some_and(|r| r.0 == ABSENT_REV)
    }

    /// The `fingerprint_version_retired` refusal with its re-mint teaching
    /// riding along — §4.2.5 typed retirement made mechanical. `scope` is the
    /// premise's scope spelling.
    #[must_use]
    pub fn version_retired(scope: &str) -> Self {
        let mut body = ErrorBody::new(ErrorCode::FingerprintVersionRetired);
        body.message = Some(version_retired_teaching(scope));
        body
    }

    /// The `fingerprint_version_unsupported` refusal with its teaching riding
    /// along — the distinct unknown-future-family refusal, never flattened
    /// into retired or mismatch.
    #[must_use]
    pub fn version_unsupported(scope: &str) -> Self {
        let mut body = ErrorBody::new(ErrorCode::FingerprintVersionUnsupported);
        body.message = Some(version_unsupported_teaching(scope));
        body
    }
}
