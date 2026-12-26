---
type: spec
id: move
status: standing
description: The move door — how `mrd move` renames or moves a page or a directory inside one root and rewrites every reference the resolver says would break, in-process, never on the wire.
owns: [the move door]
---

# The move door — `mrd move`

> **Standing:** Design law is `wire-contract.md` (one contract). Mint addresses = segments only. Receipts = armed wire facts. DuckDB/`view_path` not agent core. **Doc correct > code correct; docs first.** See `README.md`.

## §1 What the door is

```text
! mrd move <OLD> <NEW> [--dry] [--immutable PREFIX]... [--json]
```

A tip-level rename of one page or one directory inside ONE root, plus the
rewrite of every reference held by that root which the address owner says would
break. It is the composition `wire §16` names for `mv`: the link plane
(`wire §4.6`) decides *would break*, §4 below decides the new spelling, and one
whole-file replace per referring page lands it. It is a CLI door that runs
in-process (§8) and is never a wire op.

The verb is a page-taking door of the rooted family (`addr §4.6`): both
operands take the `[root:]path` spelling. A rooted OLD selects the root exactly
as a `cd` into it would; a rooted NEW must name the same root, and a different
root refuses `cross_root` with nothing moved. The §1 path law of `addr`
(no absolute path, no `.`/`..`/empty segment) binds both operands at exit 2.

## §2 Operands

- **OLD** is an existing file or directory of the root.
- **NEW** is the destination path. Two forms: a full path (`a/X.md` → `b/Y.md`,
  `a/dir` → `b/dir2`), or the **into-form** — NEW ends in `/`, or names an
  existing directory — which lands OLD under it by its own basename
  (`mrd move a/X.md b/` lands `b/X.md`; `mrd move a/dir b/` lands `b/dir`).
  On a case-insensitive filesystem, a case-only rename of OLD's leaf within the
  same parent (`a/Foo.md` → `a/foo.md`, `Foo` → `foo`) is admitted as a rename
  of OLD itself rather than occupied or into-form. Missing parent directories
  of NEW are created.
- A directory OLD moves its whole subtree: every file under it, markdown or
  not, in or out of the hash domain (`wire §12.1`). References are computed for
  the corpus members; the other files move with their directory and are
  counted (`moved_outside_domain`), never rewritten toward. One kind of
  non-member is rewritten *from* — a `.canvas` file, §4 class 5.

Refusals, each exit 1 with nothing written: OLD absent (`file_not_found`); OLD
reached through a symlinked directory, or spelled in another letter case than
the disk holds (`bad_path`, naming the on-disk spelling when it lies inside the
root); an existing ancestor directory of NEW spelled in another letter case
than the disk holds (`bad_path`, naming the on-disk spelling); NEW resolving
outside this workspace through a symlinked directory (`bad_path`); any corpus
member under OLD whose destination lies outside the hash domain (dot-segment,
non-markdown, or custom ignore in `meridian/domain.md`, `bad_path`); OLD or NEW
touching an engine machinery directory (`.git` or `.meridian` at any depth, or
`meridian` at the root, case-insensitively, lexically or through a symlinked
directory, `bad_path`); NEW
occupied — a file already there, or the into-form landing on an existing path
(`bad_path`); NEW below a file or broken symlink (`bad_path`); NEW inside OLD
(lexically, through a symlinked directory, or in another letter case), on
another filesystem, or equal to OLD (`bad_path`); OLD or NEW under an immutable
prefix (lexically or through a symlinked directory, §6, `bad_path`); the
ambiguity class (§5); the workspace write lock
still held by another writer at the end of the door's wait for it, or a corpus
that kept moving under the plan (`workspace_busy`, §8).

## §3 The rename

The rename is ONE `rename(2)` of OLD to NEW, after every rewrite of §4 has
landed (§9 states the order and why). History is never rewritten and the git
index is never touched — the operator stages the result; git detects the rename
by content. The moved files' bytes do not change, so their blob oids are
unchanged by construction: a lock row's `hash:` and `fingerprint:` stay valid
across a move, and only its `object:` can go stale — which is why §4 rewrites
exactly that field and nothing else.

## §4 What is rewritten, and the form-preserving rule

Five reference classes, all inside the caller's root. Four live in markdown
pages; the fifth lives in a `.canvas` file, which is a carrier and never a
corpus member:

1. **Body wikilinks and embeds** — `[[t]]`, `[[t#Heading]]`, `[[t#^block]]`,
   `[[t|alias]]`, `![[t…]]`: the link nodes the parse yields. Only the bytes
   of the target slot change; fragment and alias are byte-untouched. Inside a
   markdown table cell the alias pipe is written `\|` — that backslash is the
   table's byte, not the address's, so `syntax` keeps it out of the target
   (`laws.md`, the `syntax` charter) and the rewrite lands on the path slot
   before it, leaving the escape and the alias as the author wrote them.
2. **Frontmatter wikilinks** — every `[[…]]` inside the frontmatter block, in a
   scalar value (`owner: "[[USER]]"`), a flow list or a block list. The body
   parse yields no node for these (the ground-truth law keeps frontmatter
   link-free), so the door scans the frontmatter span for the wikilink
   grammar and resolves each hit through the same resolver as class 1.
3. **Frontmatter rooted strings** — a value token `ROOT:path` (the plain form
   `source: "home-wiki:domains/x/PAGE.md"`) whose ROOT names the caller's own
   root (its declared name or its bound alias) and whose path lies under OLD:
   the path part is rewritten, the root prefix kept. A token naming another
   root is that root's fact and is not touched.
4. **`meridian-lock` rows** — a row whose `object:` resolves to a moved page
   is rewritten to the page's new full path (the form `mrd pin` mints);
   `hash:`, `path:`, `fingerprint:` and every extra key stay byte-identical.
   The block is re-rendered by the lock crate's canonical writer, which is
   byte-stable for every engine-written block. Pins made FROM a moved page
   travel with it inside its own bytes; anchors minted IN a moved page are
   untouched. This is the one class an immutable prefix does not freeze (§6).
5. **`.canvas` node references** — a JSON Canvas holds two reference slots per
   node: `file`, the vault-relative path a file node points at, and the
   wikilinks inside a text node's `text`. Both are rewritten. The canvas is
   found by the hash domain's own walk with the md-only floor lifted for this
   one extension, so an ignored or dot-prefixed directory holds none.

   - **`file` is a path, not a link**: it is mapped across the move by path —
     OLD itself, or anything under a directory OLD — whether or not it names a
     corpus member, so a file node pointing at an image inside a moved
     directory follows it too. It is never re-minted to a shorter spelling: a
     canvas carries the full path Obsidian writes there.
   - **`text` wikilinks take class 1's rules exactly**, with the canvas as
     their source page — at its own path before the move and at its post-move
     path after, since a canvas inside a moved directory travels with it and
     `pick_source_relative` (§5) answers by folder. The §5 ambiguity refusal
     reaches them like any other bare link.
     They are found by the wikilink grammar scanned over the node's text — the
     scan class 2 runs inside frontmatter — because a text node is a fragment
     of markdown, not a page the corpus parse owns. A `[[…]]` inside a fence
     in a text node is therefore rewritten; a page's is not.
   - **`subpath` is a fragment** (`"#Philosophy"`), never a path: untouched,
     like the fragment of a wikilink. Edges carry no paths at all.
   - **Every other byte of the JSON is preserved exactly** — key order,
     indentation, whitespace, escapes. Nothing is re-serialized: the slots are
     located structurally in the raw bytes and replaced span-exact, the
     discipline classes 1–3 take, so the diff of a rewritten canvas is its
     changed paths and nothing else.
   - A canvas that is not UTF-8, is not one JSON object, or carries a `nodes`
     that is not an array is **reported** (`canvas_unreadable`) and left alone
     — the door never guesses at a file it could not read. A canvas with no
     `nodes` key is not that: Obsidian writes a bare `{}` for a canvas just
     created, and a file with nothing to rewrite was not a file the door
     failed to read.

**The would-break law.** A reference is rewritten iff the address owner's
answer changes: `CorpusIndex::resolve_linkpath` (`wire §4.5` stage 1; the
three-rule owner for a rooted spelling) evaluated against the post-move corpus
— every moved path re-keyed, the referring page at its own post-move path — no
longer names the file it named before. Everything else is byte-untouched: a
bare link whose basename did not change, a partial path none of whose segments
moved, a dangling link (there is nothing to protect), a link into a fence or
inline code (not a link, by the parse's own law).

**The new spelling is minted at the class the author wrote:**

| the author wrote | the door writes |
|---|---|
| the full path (case-insensitively, with or without `.md`) | the new full path (or §5 when a sibling of the referring page wins) |
| a partial path (carries `/`, not the full path) | the shortest suffix of the new path of at least two segments that resolves uniquely — never a longer path than needed (or §5 when even the full path loses to a sibling) |
| a bare name whose basename the move changed | the new basename, when unique after the move; otherwise §5 |
| a bare name whose basename did not change, or a frontmatter alias | never rewritten — an answer that flipped is §5, not a retarget |

*Uniquely* means the resolver's candidate set for that spelling, read off the
post-move index, is exactly the moved file — no source-relative tie-break
decides it. A `.md` in the spelling is kept; rewritten segments carry the
on-disk case. A lock `object:` is an engine-minted full path and always takes
the full-path row.

## §5 The ambiguity refusal

Two files of one basename make a bare link a coin the resolver decides by rule
(`pick_source_relative`: the source's own directory, then the shortest path).
This door never lets the move flip that coin silently. It refuses — exit 1,
nothing written — when after the move:

- a bare spelling's candidate set would hold more than one file AND the move
  changed that set or that spelling's answer: a page renamed onto a basename
  another page carries, a page moved so that a bare link or frontmatter alias
  now lands elsewhere, a bare link whose source moved out of the directory that
  decided the pick; or
- a path-bearing rewrite's minted full path would resolve to a sibling of the
  referring page (`x/<NEW>`) instead of the moved file (`<NEW>`), or would mint
  a bare root-level filename (`<NEW>` without `/`) whose candidate set holds
  more than one file.

Every pair is named — `(source, linkpath, candidates[])` — under
`ambiguous_ref`, in the `--json` frame beside the error and on the human face.
A collision the move neither creates nor moves into is the corpus's standing
state, not this door's finding.

## §6 `--immutable PREFIX` (repeatable)

A file under an immutable prefix keeps every word its author wrote. No body
wikilink or embed, no frontmatter wikilink, no rooted string, no `.canvas` node
slot in it is rewritten; each one that would break is reported instead — path,
line, kind, the spelling as written, the spelling the door would have minted —
and left as written, so the operator can file it where their own law keeps such
things. OLD or NEW under an immutable prefix refuses: a move into, out of, or
across a frozen tree is a write to it.

A canvas node is authored content — drawn by hand in Obsidian — so the prefix
freezes it as it freezes prose; the lock row below is the one exception, and it
is engine bookkeeping, not authorship.

**A `meridian-lock` row's `object:` is the one thing the prefix does not
freeze.** A lock row is engine bookkeeping, not authored content: the claim it
carries is `hash:` + `fingerprint:`, both content facts a move leaves intact by
construction (§3), and `object:` is a pointer this engine mints and this engine
owns. So a row naming a moved page is repointed under an immutable prefix
exactly as anywhere else — the path only; `hash:`, `path:`, `fingerprint:` and
every extra key stay byte-identical, and nothing is re-pinned. A frozen page
whose only breakage is a lock row is therefore written, and it is written with
that one slot changed. The alternative was to leave the operator a red
`file-not-found` row inside a tree their own law forbids them to repair —
`mrd check` reading red about a page that moved correctly is not a truth worth
keeping.

The prefix set is the operator's declaration on each run. The engine reads no
workspace list of frozen paths — not `meridian/domain.md` (the hash domain is
a different question), not a wiki contract's layer table — because a door that
froze content the operator did not name would be exercising a judgment the
operator owns.

## §7 Plan and receipt

`--dry` prints the whole plan and writes nothing. The real run prints the same
plan as its receipt — made over the corpus as it stood when the write lock was
taken — plus the reading back from disk. The plan is: the renames
(one row per corpus member), per-file rewrite counts by class — canvases listed
among the rewritten files, counted under `canvas` — every immutable skip, the
out-of-domain count, and the link census. After a real run the `after` census is
re-read from disk, never copied from the plan: every page and path the move
touched is read back under the lock, and a page it did not touch counts as the
sweep under that lock found it (§8). A delta larger than the reported
immutable skips is printed as such and exits 1 — the bytes landed, the plan was
wrong, and the receipt says so.

**The census counts canvas node references beside the corpus's own links**, so
a canvas the door left stale reads as a loss instead of as no change. Counted:
every ambient body and frontmatter link of a corpus page, every wikilink in a
canvas text node, and every canvas `file` node naming a markdown path. Not
counted: a canvas `file` node naming a non-markdown file — those are rewritten
but stand outside the md-only link projection (`wire §12.1`), where a
`![[diagram.png]]` embed already stands.

`--json` is one frame: `{workspace, move: {dry, old, new, kind, renames[],
rewrites[], immutable[], canvas_unreadable[], counts{}, links{before{resolved,
dangling}, after{resolved, dangling}}}}`. A refusal answers `{workspace, error}`
with the §5 pairs beside it under `move.ambiguous` — the `--json` envelope law
of the face (`status.md` § Teaching rows).

## §8 Why the daemon is not in the path

`wire §16` rules `mv` above-wire: the move is a composed consumer of the link
plane and the write doors, not a fact op — a wire op would have to carry the
emission algebra of §4, which is a corpus convention, not a wire noun. The door
therefore runs in-process, on the same guarded write functions the daemon
serves (`wire_serve::relocate::relocate`, beside `create` and `remove` that the
preset lane calls): the landing holds the workspace write flock, so
cooperating writers serialize, and a resident daemon reads the changed files
back and reports the rename on its watch plane as a `renamed` change once the
origin has left the disk.

**What the write flock covers.** No whole-corpus read or parse runs under
`.meridian/write.lock`; other writers land while the door plans.

1. *Before the lock*: on ordered kernel watch streams (Linux/Android inotify),
   an in-process kernel watcher (`notify`, symlinks and dot-directories
   skipped) is armed on the root; the corpus is read and parsed, caught up with
   what other writers landed meanwhile, the move is planned, and every
   rewritten page and canvas is staged to a temp file under `.meridian/staging/`
   (falling back beside its destination if the destination lies on another
   filesystem; any leftover temps from a dead PID are swept on entry). A page
   or referring directory another writer removes or moves while the corpus is
   being read or staged is one that left: the read goes on, and staging replans.
2. *Under the lock*: the operands are checked again, and the door proves which
   members changed since the plan. When the watcher is vouched by a cookie
   barrier (`.meridian/cookies/`, sharing one bounded timeout across its root
   probe, cookie re-arm, and sighting wait) and the domain scope on disk still
   matches, only the paths the watcher reported are read and checked — zero
   tree stats on a quiet tree, and an immediate lock release when more than 64
   paths or a canvas changed (on the final attempt, actual digests and canvases
   are verified so repeated metadata-only touches do not fail `workspace_busy`).
   On unordered backends (such as macOS FSEvents) or
   when the watcher could not arm, saw a directory change, overflowed, or timed
   out on its barrier, the door falls back to a stat sweep of the hash domain:
   bounded before reading any mover's bytes if more than 64 members moved on
   earlier attempts, and checking actual digests on the final attempt so
   unchanged touched or racy files do not spuriously fail `workspace_busy`.
   Changed pages alone are read, planned and staged again, so a link another
   writer landed during the move is rewritten like any other. Then every
   rewritten page and canvas is renamed into place, each distinct parent
   directory is fsynced once, OLD is renamed (§9), and what the move touched —
   each rewritten page and canvas, plus the member set under NEW — is read back
   under the lock.
3. *After the lock*: the link census is computed from the corpus and canvases
   the lock saw.

A change since the plan that could alter the answer for a page that did not
itself change releases the lock, and the door catches up and plans again off
it: a page added, removed or re-aliased under a name a reference to a moved
page, or a link held by one, can resolve through; a member added to or removed
from OLD; a canvas written, added or removed; more than 64 changed members.
After four plans the door refuses `workspace_busy` with nothing moved, naming
the last discard reason. A lock another writer holds is waited on for at most
5 s, then `workspace_busy`.

A `.canvas` is no cooperating writer's file, and an outside editor saving a
markdown page directly without `.meridian/write.lock` does not serialize with
the landing either: a canvas or markdown link written outside the lock after
the lock's verification and before the rename is not seen by this run's
census. A rewritten page or canvas is compared again with its pre-image as it
is replaced (§9).

OLD never crosses a symlinked directory or differs in letter case from the
disk: the corpus walk follows no symlinks and indexes the on-disk spelling, so
admitting another spelling of OLD would move the real file without rewriting
its links. Any such OLD refuses `bad_path` before anything is written, naming
the real path when it lies inside the root (§2). A symlink at OLD's leaf
itself (with real ancestor directories) still moves as a symlink.

NEW may lie in a directory reached through a symlink, provided the canonical
destination stays inside this workspace root and outside engine machinery
directories and `--immutable` prefixes (§2). The corpus walk follows no
symlinks: it finds the file at its real path, so a link that names NEW dangles,
the census read back counts it so, and the exit is 1.

The in-process consequences are stated, not hidden: there is no seq sink, so
no Delta is minted and `changes_seq` does not move (the fingerprint does —
`status.md` § Known gaps); the armed plane does not fire on this door, in the
ambient spelling or the rooted one — which is why the rooted spelling adds no
bypass the ambient spelling lacks, and why `move` is rooted-capable where the
preset lane still refuses (`addr §4.6`): it selects the workspace the way a
`cd` would and has no daemon route to wait for.

## §9 Crash honesty

Order: NEW's directory is made (and any empty directory this run created is
removed on any exit before the rename), the door verifies canonical NEW's
parent is not inside canonical OLD, shares OLD's filesystem, and admits a
probe rename from OLD's parent to NEW's parent, then every referring page is
rewritten — one atomic replace each, tmp + fsync + rename — and the rename of
OLD is the last act. A crash before the last act leaves rewritten links naming
a NEW that does not exist yet: visible as dangling, repaired by running the
same command again, whose plan finds nothing left to rewrite and performs the
rename. A crash mid-rewrite leaves some pages rewritten; the re-run rewrites
the rest. Before committing any referrer that rewrites an ambient link targeting a moved
page (markdown wikilink/embed/frontmatter or `.canvas` text-node wikilink —
across full paths, shortest unique suffixes, and bare-name renames, excluding
disambiguation rewrites to unmoved twins, rooted spellings, lock rows, and
`.canvas` `file` nodes) under `write.lock`, the door durably records `(OLD, NEW)`
and each such referring path alongside the BLAKE3 digests of its pre-image and
post-image plus its minted `(link_key -> destination)` map in a per-move entry
under `.meridian/move-journal/` (written via temp file + `fsync` + atomic
`rename` + directory sync, syncing newly created parent directories, read
non-blocking without following symlinks and propagating non-absence I/O errors
on the journal file, aborting before any write if the journal cannot be
persisted); during this pre-commit write, uncommitted Run 2+ upgrades
(including non-minting rewrites of already-journaled files) are staged in a
separate per-entry `pending` transition (`{ pre, post, minted, retired }`)
without mutating committed `(post, minted)`: on retry `read_move_journal`
collapses `pending` into committed `(post, (minted - pending.retired) ∪
pending.minted)` and classifies the file as confirmed when
`live == pending.post`, discards `pending` cleanly when `live == post`
(confirmed) or `live == pending.pre` (admitted outside-edited file untouched
across a pre-commit crash, kept as `edited` against committed `minted`), treats
explicit JSON `null` for `pending`, `pending.pre`, or `pending.retired` as
absent and fails closed on a malformed `pending` field rather than silently
dropping the entry, and
on any other outside edit (`live ∉ {pre, post, pending.pre, pending.post}`)
discards `pending` when `((minted - pending.retired) ∪ pending.minted) ==
minted` (full map equality) and otherwise fails closed with an I/O refusal
naming the path, journal file, and pending keys rather than guessing; on a
caught partial failure, `sync_journal_after_failure` collapses only
confirmed-committed (unrestored) entries and clears `pending`.
Disambiguation-only rewrites commit ahead of rewrites that mint
links to moved pages. Recovery never depends on OLD's POSIX inode, so atomic
edits (`mrd put`, editor saves, or OLD self-rewrites) between interruption and
retry never invalidate an active journal, nor does an intruder occupying NEW
(`taken_while_landing` or an intruder-stranded case-only rename). The entry is
removed only after OLD is renamed and its parent directories are synced (or on a
failure rolling back with zero admitted prior entries surviving, never wiping a
prior interrupted run's admitted entries or another move's entry), and stale
entries whose OLD vanished on disk (including `ENOTDIR`, with no stranded
case-only rename temp) are ignored and pruned under `write.lock` by `mrd move`,
`mrd remove`, `mrd create`, middleware births in `mrd put`, and replication
births. When a retry of the same `(OLD, NEW)` matches that entry (verified again
under `write.lock`, including the live digest of each outside-edited entry), a
recorded path is treated as resuming when its live bytes match its recorded
post-image digest (or, after an outside edit away from both pre-image and
post-image, when it carries no remaining unrewritten ambient link — excluding
links matching its recorded minted pairs and intentionally kept `Decision::Keep`
links — and no unrewritten rooted wikilink, `frontmatter_rooted` string,
`meridian-lock` row, or `.canvas` `file` node targeting a moved page, where
rooted wikilinks and `meridian-lock` `object:` rows whose mapped replacement
already equals the current spelling are kept as already rewritten); in
those paths, an ambient link matching a recorded minted `(link_key -> dest)`
pair is kept untouched iff it still resolves cleanly to `dest` under the
post-move index (via `resolve_linkpath` for path-bearing spellings and unique
`linkpath_candidates` for bare names) and otherwise upgrades to a longer unique
suffix / full path (or refuses `AmbiguousRef` if bare) without falling back to
the pre-move index — even when another page or alias currently matches it before NEW
exists — while uncommitted files (including outside-edited uncommitted mixed
files), unrecorded files, and fresh moves still protect legitimate links under
§4–§5. Multi-file atomicity is absent, as `wire §6.5` says of
every multi-file write, and a rename-first order would have left the origin
gone with no command that converges.

Each rewritten page and canvas is compared with the bytes its plan indexed
immediately before it is replaced. A file some writer outside the lock changed in that
moment is not overwritten: when nothing has landed yet the door plans again;
when some pages have, it refuses, says how many, and the same command run again
converges as above.

The rename never replaces what is at NEW: a file or directory a writer outside
the lock put there after the check stays, and the door refuses `bad_path`. On
that refusal — or any other rename failure after pages landed — every committed
file whose live bytes still match what this move just wrote is restored to its
pre-image under `write.lock`, never overwriting a newer outside save. When all
are restored, nothing on disk names NEW and freeing NEW by any means (including
`mrd move`) leaves every link intact; if NEW is now occupied by a directory,
the refusal warns to move or remove that directory before retrying so the same
command does not take the into-form and land OLD inside it. If any file could
not be restored because an outside writer saved to it in that window, the error
says how many files still name NEW and tells the caller to move what is at NEW
away with a plain filesystem `mv` (not `mrd move`, which would retarget those
links) before retrying.

On a case-insensitive filesystem, a case-only rename of OLD's leaf uses one
atomic `rename(2)` where the OS updates directory casing in place (macOS).
Where plain `rename(2)` is a case-preserving no-op (Linux `casefold`), the door
renames through a sibling `.mrd-move-case.<pid>.<ns>.tmp`: if step 2 fails and
restoring OLD also fails (e.g., an outside writer recreated OLD in that
two-syscall window), the error names the `.mrd-move-case.*` path where OLD's
bytes remain so the caller can restore it with a plain filesystem `mv`; a kill
between the two syscalls leaves the same dot-prefixed temp file beside OLD for
the same manual `mv` back before retrying.

A failure after the rename — a directory sync, the read-back — is an error that
says OLD was moved: the move stands and is not to be run again.

## §10 Jurisdiction and stated limits

- **One root.** References held by other roots — a rooted string in another
  wiki's frontmatter, a cross-root pin — are not enumerated; enumerating them
  costs a corpus parse per bound root. `mrd walk OLD --down` before the move
  lists the pinners across roots; afterwards those roots' own `mrd check`
  reads their stale rows red. A plain `root:path` held by another root, in
  frontmatter or backticked in a body, is no `link` row there, so no check in
  that root reads it stale; a text search of that root for
  `<this root>:<OLD>` finds it.
- **Non-markdown targets** (`![[diagram.png]]`) and markdown outside the hash
  domain move with their directory; their references are not computed — the
  link projection is md-only (`wire §12.1`).
- **Markdown-link URLs** (`[t](root:path)`, `addr §9` position 2), a
  backticked `root:path` in a body, and prose mentions of a path are not
  addresses this door reads.
- **`.base` files are not this door's.** The engine reads them — `view` parses
  a Base into the `base` relations (`base-projection.md`) — but the move door
  rewrites nothing in one. An Obsidian Base is a YAML view whose filters select
  notes by folder path, so a moved directory leaves its views selecting
  nothing, and, unlike a canvas, silently: a Base that matches no note renders
  as an empty table, not as a broken link. The path inside a filter expression
  is an argument to a query language, not an address this door owns, and
  rewriting it would mean interpreting that language. Sweep them by hand after
  a move:

  ```text
  grep -rln 'domains/knowledge/meridian' --include='*.base' .
  ```
- **Performance.** One corpus parse, before the write lock. Under the lock,
  when the in-process watcher is vouched by its cookie barrier, verification is
  O(changed paths) — zero tree stats on a quiet tree — plus the pages the move
  writes and, for a directory, a walk of its subtree; it does not grow with
  the size of the corpus. When the watcher is unavailable or unvouched, the
  fallback is one bounded stat sweep that exits before reading mover bytes once
  more than 64 members moved. `MRD_TIMING` reports the parts (`run-plane.md` §
  Timing phases).

## §11 Exit triad

0 moved, or a dry plan that would move · 1 refused — every engine refusal, the
engine's verbatim message (`file_not_found`, `bad_path`, `ambiguous_ref`,
`workspace_busy`), and a read-back delta the plan did not predict · 2 bad
invocation — flags, a missing operand, the §1 path law, before anything is read.
