---
type: spec
id: merkle
status: standing
description: Normative hash law for `node_rev` and the workspace merkle fingerprint (two law versions, radix-256 from the cutover), plus the resident tree that serves it, with worked examples.
owns: [node_rev, merkle encoding, resident tree, event feed]
---

# node_rev + workspace fingerprint (merkle) spec

> Standing law: `README.md` (process and standing corrections) and `wire-contract.md` (the wire contract).

**Scope note:** hash law for `node_rev` and the workspace merkle (fingerprint), plus the **resident tree** — the engine-held instrument that serves that law (§6: structure, stable-read protocol, stamps, event feed, checkpoint). It does not define section address grammar; mint-plane hpath stays segments only. Generator assets: `node-rev-merkle-spec.assets/`.

**Binds:** what bytes are hashed (§2, §3), how file leaves compose into the 32-byte workspace fingerprint (§4), how one `splice` updates that fingerprint incrementally (§5), and the resident tree with its event feed (§6).

The design noun is **`fingerprint`**, the workspace content hash; the wire spells the field `root` in v2 vocabulary, re-keyed to `fingerprint` under `contract:"v3"` (`wire-contract.md` §1). Wire integrity is `fingerprint` + `if_fingerprint` + `diff`, with no `guard` op (`wire-contract.md` §4.7). The scoped-premise surface — `scope`, `guards[]`, `scope_bytes`, `absent` — is `wire-contract.md` §5.4's to spell, against §7's grain ladder. Three laws bound the design: no snapshot files (the §6.5 checkpoint is a disposable index), no second database, Rust memory disposable.

## 0. Design inheritance — the merkle-root-spike, absorbed

An earlier merkle-root prototype was folded in: scheme adopted, blake3-256 for xxhash64, persistence layer dropped.

**Taken:**

- the injective **interior encoding** — a directory's hash over its sorted child entries — whose length prefix and type byte block sibling-boundary reinterpretation;
- names hashing into the **parent**, so a rename is remove+add there and leaves untouched;
- the **diff shape** — equal roots ⇒ one comparison (the commit fast path), unequal ⇒ descend only unequal branches, naming every drifted path in one pass, remove+add on species change, whole-subtree enumeration on add/remove;
- the **pluggable leaf hasher seam** (§3);
- the **measured envelope** (M4 Max): a 4,141-node tree → root 74ms, a 9.5GB/50,319-node corpus → 2.2s warm / 5.2s cold.

§4.1 and §4.2 carry the rest as law: git-style empty-dir pruning, the unhashed root name, unhashed file modes, byte-sorted child names.

**Rejected:**
- **Snapshot persistence** (a `Save`/`Load` format outside the hashed dir) — violates law 2 (Rust memory is disposable; disk stays markdown only); the root re-derives on demand (§6–7). The ban covers **trusted** snapshots; §6.5's disposable, checksummed, identity-bound checkpoint is the allowed opposite.
- **xxhash64 width** — 64-bit is a race detector, not collision-resistant; §1 rules blake3-256.
- **mtime+size leaf cache** — its lie window (same mtime+size, different bytes) buys warm-rebuild speed the resident, event-fed tree (§6) does not need; cold start eats the 2–5s. Under §6 the memo — the cache of per-file leaf digests — is keyed by `StatKey` (device, inode, size, mtime, ctime), and §6.2's watermark closes that window.

## 1. One hash family: BLAKE3-256

Every hash here — `node_rev`, file leaf, interior, workspace fingerprint — is BLAKE3-256: one primitive, one implementation, no mixed families. It is crypto-grade at xxhash-class speed, and the 32-byte fingerprint is law 2's cursor.

- **`fingerprint`** = `"b3:" + 64 lowercase hex chars`, algorithm- and domain-prefixed (`wire-contract.md` §1 / §12). Short `"b3:88d2aa"` forms in old examples are non-normative abbreviations.
- **`node_rev`** = the first **16 lowercase hex chars** (64 bits) of the node hash, unprefixed: enough to detect races in one node's edit history. The fingerprint is the integrity cursor and keeps full width.
- Both are opaque to clients: equality only.

## 2. node_rev — what bytes are hashed

`node_rev = hex(blake3(node_span_bytes))[:16]`, `node_span_bytes = raw_file_bytes[span.start : span.end)` — the node's **span bytes exactly as issued** (`wire-contract.md` §1 span sub-laws; leaf block spans exclude the final line terminator).

- **Section** (heading ref via `resolve`): heading-inclusive (heading line through end of subtree), so `node_rev` covers the heading and a rename invalidates the token. `content_span` (`wire-contract.md` §1 rev sub-laws) is a write-target convenience and mints no rev.
- **Frontmatter**: the whole-block span, `---`…`---` inclusive (`wire-contract.md` §18 row 3, span-lawed with the section family). The per-key grain mints its own rev, `prop_rev` (§2.1). The delta sub-array `keys:[{key, change, value_rev}]` (`wire-contract.md` §7.4) is future-only.
- **Other node kinds** (`toc`/`extract` — `wire-contract.md` §4.1/§4.3): their `wire-contract.md` §1 span, verbatim.
- **No normalization of content**: no newline canonicalization, no trailing-space trim, no NFC. Raw bytes only: otherwise two equal revisions could denote different disk states.

### 2.1 `prop_rev` — the per-key frontmatter CAS token

`prop_rev = hex(blake3(fm_key_grain_span_bytes))[:16]` — §2 applied at a finer grain, one frontmatter key instead of the whole block: same family (§1), same 16-hex width, same equality-only opacity.

**The grain.** `fm_key_grain_span` = the key line plus every indented continuation line of a block value. The key name is inside the span; the end excludes the last content line's terminator (§1 leaf law). A blank line joins the grain only if a later indented line extends past it; trailing blanks belong to the inter-key gap. The scan stops at the next column-0 non-blank line or the block end.

**Why it exists beside the block-grain `node_rev`.** A frontmatter node's `node_rev` covers the whole block, so every key shares one token (6586/6586 multi-key documents in a 6586-document corpus). Guarding one key with that token refuses `cas_mismatch` when any other key moves. Block grain says whether the frontmatter moved, never whether a single key moved. Both revs are additive.

**One owner, three faces.** Only `model::resolve(doc, Ref::FmKey(key))` computes the token, the value the write door (where a write enters the engine) compares `if_node_rev` against; every face **serves** it.

| Face | Spelling |
|---|---|
| the write door's guard | `if_node_rev` on an `fm_key` target (`wire-contract.md` §4.7) |
| the composed read | `props[].prop_rev` (`wire-contract.md` § A.3) |
| the corpus projection | the `frontmatter.prop_rev` column (`mrd sql`) |

The projection's `frontmatter.node_rev` column keeps block-grain meaning.

**Stored form, never decoded.** `prop_rev` hashes source bytes (`wire-contract.md` § A.6.2): a guard token must distinguish `owner: ""` from `owner:`, which the value-plane decode (`wire-contract.md` § A.6.1) collapses into one state.

## 3. File leaf hash — and why there is no per-file sub-merkle

`leaf(file) = blake3(raw_file_bytes)` — full 32 bytes, whole file, for every path in the **hash domain** (`wire-contract.md` §12: md-only floor, default/custom ignores via `meridian/domain.md`). Non-domain paths never enter the tree.

Section-grain leaves (§0's seam) are **rejected for tree composition**: the whole-file hash already changes iff any node's bytes change, and sub-file drift-naming comes free from the parser (`toc`/`extract` diff, or `DiffSections`-style rev-table comparison at ~0.2ms/file). `node_rev` holds node-grain integrity (§2), the tree file-and-above (§4).

Files that are **not valid UTF-8** still get leaf hashes and enter the root but serve no spans or nodes (wire `invalid_utf8` law): integrity coverage and span service are independent.

## 4. Tree composition — leaves to the 32-byte workspace fingerprint

Two interior laws exist — two encodings for folding a directory's children
into one hash. **Merkle law 1** (§4.1, the flat encoding) is the shipped law,
retiring at the one-time cutover; **Merkle law 2** (§4.2, the fixed-256 radix child map) is the law of the first scoped-token version. Exactly one law is current per workspace; no dual-hash serving window. The cutover is a priced protocol, paid once, behind the pre-cutover code blockers §4.2.5 names.

### 4.1 Merkle law 1 — the flat interior encoding (retiring at the cutover)

The inherited scheme, blake3-256 for xxhash64:

```
interior(dir) = blake3( concat over children sorted by name-bytes:
 varint(len(name)) ‖ name_bytes ‖ type_byte ‖ child_hash_32B )
type_byte: 0x00 = file, 0x01 = dir
```

- Children sorted by raw name bytes (§9 for the unicode caveat); symlinks skipped (§9); empty dirs pruned bottom-up (a dir with all children pruned is pruned too); the workspace tree root always exists.
- **`name_bytes` are the exact on-disk bytes of the child's name** — on Unix, the `OsStr` bytes verbatim (§9). `to_string_lossy` on the hash path is a spec violation: two non-UTF-8 names decoding to one replacement string would collapse to one leaf. A `\` inside a name is a name byte, not a separator.
- The workspace directory's own name is not hashed (no parent to hold it), so identical content gives an identical root.
- **`fingerprint` (wire noun)** = the workspace tree's interior hash, `b3:<64hex>`; the prefix may advance with the domain `version` (`wire-contract.md` §12.3). A file-scope leaf hash is that file's leaf, not a second wire "root" op.
- **Why it retires:** re-folding a directory re-encodes every child, so a flat 100,000-file folder stays O(100,000). Keeping this encoding and sharding later is rejected; the cutover is taken while no scoped tokens exist in the wild.

### 4.2 Merkle law 2 — the fixed-256 radix child map (the new hash-law version)

Each directory's child list is a canonical radix map, fanout fixed at 256 — one slot ("bucket") per byte value — so one change re-hashes a bounded number of vertices (the nodes of that map), never every sibling. Canonical: history never affects the result. Updating one entry touches the vertices on its key path (bounded by the name's byte length) plus one directory node per ancestor; sibling count appears nowhere.

**Carried over from law 1 unchanged:**

- the hash family (§1);
- the untagged leaf law (§3) — a leaf stays the plain blake3 of the file, checkable with any b3 tool and reusable across the cutover from the `StatKey` memo, while the kind byte beside every hash prevents cross-kind confusion;
- raw name bytes, byte-order sort and zero normalization (§9);
- symlinks skipped (§9);
- empty directories pruned bottom-up;
- the workspace root's own name never hashed;
- file modes never hashed.

**Definitions.** A child set `C` holds entries `(name, kind, hash)`: `name` = the child's exact on-disk name bytes (§9), `kind` = file or dir, `hash` = its 32-byte value (file → §3 leaf; dir → §4.2.3 value). Names are unique in `C`; one name arriving as **both** kinds is the collision case (§4.4). Every varint is unsigned LEB128 in **minimal-length form**; a non-minimal varint is illegal. Byte comparisons are unsigned.

#### 4.2.1 The canonical radix trie over `C`

The child map is the radix trie over `{name}` built by this recursion; no other shape is legal for a given `C`.

```
build(S, pos):                      # S = entries; pos = name bytes consumed
  ext      = longest common prefix of { name[pos..] : entries in S }
  pos'     = pos + len(ext)
  terminal = the entry whose len(name) == pos'
             # at most one NAME; a file+dir collision at that name is one
             # terminal with two values (§4.4)
  groups   = partition of the remaining entries by the byte name[pos']
  children = { b → build(groups[b], pos' + 1) : each byte value b present }
  return vertex(ext, terminal, children)

child map of C = build(C, 0)        # the root vertex
```

Invariants forced (an encoder emitting anything else is out of law): a vertex with no terminal has ≥ 2 children (else `ext` was not longest); a vertex with no children has a terminal; vertex count ≤ 2·|C| − 1; fanout ≤ 256.

#### 4.2.2 Vertex hash — bucket layout and the empty-bucket rules

A vertex hashes its own prefix (`ext`), its terminal entry if it has one, and
its occupied child slots:

```
vhash(v) = blake3( "mrk2.vtx" ‖ varint(len(ext)) ‖ ext
                   ‖ terminal_frame ‖ children_frame )

terminal_frame — exactly one of three markers:
  0x00                                   no terminal at this vertex
  0x01 ‖ kind_byte ‖ hash_32B            one terminal
                                         (kind_byte: 0x00 file, 0x01 dir)
  0x02 ‖ file_hash_32B ‖ dir_hash_32B    the §4.4 collision terminal —
                                         both kinds, fixed order, no
                                         kind bytes (the order spells them)

children_frame:
  varint(n) ‖ n × ( slot_byte ‖ vhash_32B )   slot bytes strictly ascending
```

Domain tags are the literal 8 ASCII bytes shown: no terminator, no length prefix (§4.3).

- An unoccupied slot contributes **nothing** — no placeholder byte, no zero hash; occupied slots only.
- A vertex with no terminal and no children is unrepresentable.
- On delete the map re-canonicalizes as if the entry never existed: a vertex left with one child and no terminal merges into it (prefix re-extends), and an empty slot vanishes from its parent's frame. No tombstones, no retained split points.

#### 4.2.3 Directory value and the workspace fingerprint

```
dir(d) = blake3( "mrk2.dir" ‖ vhash(child map of C) )    # C nonempty
dir(workspace root with C = ∅) = blake3( "mrk2.dir" )    # the empty tree
```

- The `mrk2.dir` wrap gives a directory one value whatever its trie shape, and
  keeps directory values apart from vertex values (§4.3).
- Only the workspace root may be empty; non-root empty directories stay pruned.
- The **workspace fingerprint** = `dir(workspace root)`; a child directory's value is the `hash` in its parent's child map, and a file-scope value is its §3 leaf.

#### 4.2.4 The cost law, stated

A one-entry change re-hashes its key-path vertices (bounded by the name's byte length; typically 1–3 with compression), the `mrk2.dir` wrap, then the same per filesystem ancestor. Each vertex pre-image is at most `8 + varint + len(ext) + 65 + varint + 33·256` bytes, ≈ 8.5 KiB at full fanout — bounded by the 256 fanout, never directory width. Law 1 re-encoded every sibling: O(width), unbounded.

The flat-100k acceptance gate publishes operation counts: per-commit unrelated-member stat/read/hash counters = 0, plus the flat-100k directory case, held to the same vertex count. Calibration: a live corpus's maximum directory width was 428.

#### 4.2.5 Versioning — one law current, typed retirement

- The hash-law version is its own dimension, **orthogonal** to the workspace-domain version: the `mrk2.` tags bind it into every interior value, so law-2 and any future law-3 values never collide over identical structure. The wire prefix advance (today `b3:`) is `wire-contract.md` §12.3's.
- At the cutover every **token** value changes; leaf values survive but re-spell under the new version prefix.
- Three errors, three facts, never flattened (§7): an old-law token refuses **`fingerprint_version_retired`** with re-mint teaching, never `fingerprint_mismatch`; an unknown **future** family refuses a distinct unsupported-version error; only a current-family unequal digest is the scoped mismatch.
- **No dual-hash serving window** — keeping two trees for old tokens is waste (requirement 6). The cutover is paid once per workspace, never on every read; `sub` re-baselines at a labeled epoch boundary, never a silent chain break.
- **The cutover walk** runs behind three pre-cutover code blockers (cursor identity, the hash-law version dimension, durable cutover authority state): `OLD_SERVING → DRAINING → no-return boundary → NEW_BUILDING → NEW_COMMITTED → reopen`. One durable act crosses the no-return boundary: making the cutover record's `NEW_BUILDING` state durable. Before it the old law answers guards; after it, old-family tokens refuse `fingerprint_version_retired`.
- **The downgrade fence never activates.** `crates/fs/src/fence.rs` is dormant (`activate` has no production caller) and the threat model is empty, so it is no cutover blocker. This law's axis is old-**token** refusal, not old-**binary** fencing.
- **The shadow build is not built.** The one-time per-workspace pause is accepted; no second tree beside the serving one, even as preparation. Acceptance records the real pause and does not gate on a budget.

### 4.3 Domain tags — one table

Every interior hash in law 2 starts with an 8-byte ASCII domain tag, and the three are equal length differing at byte 5, so they are prefix-free. Content leaves are untagged (§4.2).

| tag (8 ASCII bytes) | over |
|---|---|
| `mrk2.vtx` | a radix-map vertex (§4.2.2) — hash-law internal, see below |
| `mrk2.dir` | a directory's child map (§4.2.3) — the scoped directory value |
| `mrk2.fst` | a forest fold (§4.3.1) — a derived match set, never a directory |

**Vertices are hash-law internals.** A caller premise (the claim a guard carries, §7) names **path** nodes only:
workspace root, folder, file leaf, or `absent` — a lawful path with no node. Vertices and slots are hashed, never addressable as a `scope`, and no wire surface mints or compares one.

#### 4.3.1 The forest fold — its own domain tag

A set premise ("all files matching `a/*.md`"; "the rows this query scanned") guards a **derived match set**, not a directory, so its fold carries its own tag:

```
forest(M) = blake3( "mrk2.fst" ‖ varint(n)
                    ‖ n × ( varint(len(path)) ‖ path_bytes ‖ leaf_32B ) )
```

- `M` = exactly the matching members: workspace-relative paths in raw bytes, segments joined by `/` (0x2f, which a POSIX name cannot contain), strictly ascending; `leaf` = each member's §3 leaf hash; `n` = |M|.
- Computed from the resident listings at O(dir width), zero byte I/O. A **matching** new sibling moves the fold; a non-matching one never does. Deletes and renames are caught by two-point set comparison (entry vs live expansion).
- `n = 0` is legal: `blake3("mrk2.fst" ‖ 0x00)` is the fold of "nothing matches", a mintable premise guarding continued emptiness.
- The subtree fold (`mrk2.dir` at a folder scope) stays the conservative fallback and the explicit directory-premise form.
- Consistency law: every set premise — pattern root, selector root, sql provenance — validates against the **tree**; no premise consults the journal.

### 4.4 Name collisions — lint loud, refuse at address time

Law 1 ignored file/dir name collisions both ways, which left some path's bytes outside the fold. Law 2 closes both halves:

- **Both kinds enter the fold.** A name reaching one child map as both file and directory (however composed, e.g. via the write overlay) is one key whose terminal carries both values (`0x02`, §4.2.2); no bytes sit outside the integrity surface.
- **The build lints the collision loudly** — a named diagnostic on every build, never silence — and serving continues: one odd name must not take a workspace down.
- **Collision paths refuse addressing.** The colliding path, and every path through it, refuses **`scope_unresolved`** (fix class) at mint and at guard: `scope: "x.md"` cannot say which kind it premises, and an ambiguous premise is no premise — also the forest digest's precondition (§4.3.1).
- Collision paths stay integrity-covered but unaddressable, even as §9's non-UTF-8 posture retires behind `scope_bytes` (§7): a byte-exact arm says which bytes, no premise arm says which kind.

## 5. Worked example (law 1)

Workspace: two entries. `notes.md` = `"# Notes\n\nhello\n"`; `tasks/x.md` (64 bytes) =

```
---\ntitle: demo\n---\n\n# Alpha\n\nbody line one\n\n## Beta\n\nbeta body\n
```

Node spans (wire law: block spans exclude the final line terminator):

| node | span | node_rev = blake3(span bytes)[:16] |
|---|---|---|
| frontmatter | `[0,20)` (`---\ntitle: demo\n---\n`) | `c93f2c5ca47ac0a0` |
| section `#Alpha` (resolve, heading-inclusive) | `[21,64)` | `3d5903c3604ee3ac` |
| section `#Alpha/Beta` | `[45,64)` | `780d2fb4cf68f60f` |

> **Frontmatter row receipt.** Frontmatter is terminator-inclusive: a
> fence-to-fence container span-lawed with the section (newline-inclusive)
> family, not the leaf-block family (`wire-contract.md` §18 row 3, declared
> waiver). The engine never serves the leaf-law `[0,19)`. Regenerated over
> these two files, byte-exact:
>
> ```
> $ printf '%s\n' '{"id":1,"op":"hello","proto":1,"client":"spec-regen/0.1","workspace":"/path/to/fixture-workspace"}' \
>                 '{"id":2,"op":"toc","path":"tasks/x.md"}' \
>   | nc -U "$SOCKET"   # the daemon's short hash-keyed sock — `hash(cache_root)` under $XDG_RUNTIME_DIR/mrd (Linux) or ~/.cache/mrd-run
> {"id":2,"ok":true,"body":{"path":"tasks/x.md","file_rev":"1e56548abcd43053",
>  "root":"b3:807b69c693ad2c65e290422a1123198f22be6161c2caa43d71fab029fa4763cd","nodes":[
>  {"kind":"frontmatter","span":[0,20],"node_rev":"c93f2c5ca47ac0a0","text_prefix_16b":"---\ntitle: demo\n","keys":["title"]},
>  {"kind":"heading","level":1,"hpath":[{"h":"Alpha"}],"span":[21,64],"content_span":[29,64],"node_rev":"3d5903c3604ee3ac","text_prefix_16b":"# Alpha\n\nbody li"},
>  {"kind":"heading","level":2,"hpath":[{"h":"Alpha"},{"h":"Beta"}],"span":[45,64],"content_span":[53,64],"node_rev":"780d2fb4cf68f60f","text_prefix_16b":"## Beta\n\nbeta bo"}]}}
> ```
>
> Response reflowed for line width only; values verbatim, matching the rows
> and fingerprint pinned above.

Leaves (blake3 over the raw file):

```
leaf(tasks/x.md) = 1e56548abcd43053053ef8f06b68c3261a7d29aa2a03aaa80b0a2f204d213d7e
leaf(notes.md) = 96c26935d00a13398c39887a29adeb554d351b6863ec776c31d4a7f7f93f1875
```

Interior `tasks/` — 38-byte pre-image, one child entry: `04` (varint len 4) ‖
`x.md` ‖ `00` ‖ leaf:

```
pre-image: 04 78 2e 6d 64 00 1e56…3d7e
interior(tasks/) = f7a2e4b1af9ef2aa9d57abaa4375e6cff8c474c2f6dd788bc6a9d2543f0277fe
```

Root — entries sorted by name (`notes.md` < `tasks`), 81-byte pre-image
`08‖notes.md‖00‖leaf ‖ 05‖tasks‖01‖interior`:

```
fingerprint = b3:807b69c693ad2c65e290422a1123198f22be6161c2caa43d71fab029fa4763cd
```

**Incremental update:** splice Beta's body `beta body\n` → `beta body v2\n`;
exactly one path recomputes:

```
node_rev(#Alpha/Beta): 780d2fb4cf68f60f → f34813be3889438e
leaf(tasks/x.md) : 1e56…3d7e → b78aa71202f4273e830ace6c7844b8943a53c04d1bab719586af2c3a307907ef
interior(tasks/) : f7a2…77fe → 234267c9a1b642b751e50dabed092664a0013fce2c1b22738f6279ac99075a4f
fingerprint : b3:807b… → b3:a1f7bb8e46227d0c44df8c993fa1ab066b299d275d01d81e5dd6c40ba665b7c2
leaf(notes.md) : unchanged (96c26935d00a1339…)
```

From `node-rev-merkle-spec.assets/worked-example-gen.go` +
`node-rev-merkle-spec.assets/go.mod` (blake3-256), the test-suite fixture
seed. Interior and fingerprint values are law 1; `node_rev` and leaf values
are law-independent, surviving the cutover.

### 5.1 The same workspace under law 2

`notes.md` and `tasks` share no first byte (`n` = 0x6e, `t` = 0x74): the
child map is one root vertex over two leaves:

```
v_n  ext="otes.md"  terminal=(file, leaf(notes.md))  children=∅
     pre-image: "mrk2.vtx" ‖ 07 ‖ 6f 74 65 73 2e 6d 64 ‖ 01 ‖ 00 ‖ leaf(notes.md) ‖ 00
v_t  ext="asks"     terminal=(dir, dir(tasks/))      children=∅
     pre-image: "mrk2.vtx" ‖ 04 ‖ 61 73 6b 73 ‖ 01 ‖ 01 ‖ dir(tasks/) ‖ 00
root ext=""  terminal=none  children={ 0x6e → v_n, 0x74 → v_t }
     pre-image: "mrk2.vtx" ‖ 00 ‖ 00 ‖ 02 ‖ 6e ‖ vhash(v_n) ‖ 74 ‖ vhash(v_t)

dir(tasks/)  = blake3("mrk2.dir" ‖ vhash( "mrk2.vtx" ‖ 04 ‖ 78 2e 6d 64 ‖ 01 ‖ 00 ‖ leaf(tasks/x.md) ‖ 00 ))
fingerprint  = blake3("mrk2.dir" ‖ vhash(root))
```

Reading the frames back against §4.2.2: `07 ‖ "otes.md"` is the varint-framed
`ext`, `01 ‖ 00 ‖ hash` a one-terminal frame of kind file, and the trailing `00`
a `children_frame` with n = 0.

At scale, 100,000 names sharing `2026-08-1` collapse into one vertex's `ext`;
a key path stays a few vertices deep.

Law-2 arm of the same generator; re-derived byte-identically by the engine
encoder `crates/fs/src/radix.rs`, gate
`crates/fs/tests/radix_gate.rs::spec_worked_example_law2_byte_identity`:

```
vhash(v_x, tasks/ map) = 2ca0edd90ba490f03108cd25dd5d12ab21ecb51950a904466588ffffda6588e8
dir(tasks/)            = ef0e7e2eca3cacfcc3bf8fded1454d65645a5a20359c770d6e2dea009d285bd2
vhash(v_n)             = 267b393de0d71194cf17376fef3017d11951b31fab29f70c0637730d0859910c
vhash(v_t)             = a7cbe077445b77bc24873902ce9e896e91f5dd9fcce5d224e4180f4b9bd0e7d9
vhash(root)            = de4f14de1fe5206850e917db2e5ea95306b6b7cfc5935da496a4c92c979fb952
fingerprint (law 2)    = d53c447167825d40f442c65b10f5ae2c6176a49e1e2d8237902d7eaa3008319e
```

Bare 64-hex: the law-2 wire spelling rides the `wire-contract.md` §12.3
prefix ladder, which that contract advances. The §5 splice under law 2
recomputes exactly the `x.md` key path:

```
leaf(tasks/x.md)    : 1e56…3d7e → b78a…07ef   (law-independent, as §5)
dir(tasks/)         : ef0e…5bd2 → e4f51f04970d9feb5c680de5534e1824b27d2660577395e5fadcd9d82fb8a967
fingerprint (law 2) : d53c…319e → 6aab1dd1ef89648508430e0ded866c6ad964b1074fc9b624d025f5c27d10fc58
vhash(v_n), leaf(notes.md): unchanged
```

## 6. The resident tree — memory-held, event-fed, checkpointed

The resident tree is the engine-held instrument that serves this hash law.
Derive-on-demand — full sweep and fold per pass, no persistence, cold rebuild
per start — was rejected: two flock-held full-corpus reads per guarded write
(~1.5 s) for 32 bytes, and root-grain world guards.

### 6.1 The resident structure and the own-write overlay

The tree lives in `fs::DomainCache`, which already holds per-file leaf digests
keyed by `StatKey` (device, inode, size, mtime, ctime) and per-directory
listings — no second subsystem beside it. Per node: the §4.2 child map, the
cached 32-byte fold, a dirty bit, a `last_seq` stamp (§6.3).

- **Own writes update the tree synchronously.** A commit replaces the leaves it
  wrote and re-folds the ancestor chain (one leaf + 13 levels: 13.6–20.6 µs,
  median 14.0 µs, measured). `root_after` / `fingerprint_after` derives from
  that overlay, never from a second corpus read (`DomainLeaves::overlay`'s own
  doc law); the overlay includes the receipt append the engine composed, with
  no post-apply reload. A domain-config write applies
  `DomainCache::overlay_config`: the new `Scope` from the commit's own
  config bytes replaces membership on the overlay's leaves — departed members
  drop, version and ignore rules update, no disk walk, no new member read —
  and then the config's own leaf lands under those rules, in the same memo
  hold: the rules say whether the config is a member. New rules can admit
  files the commit did not read, so they note a loss (§6.2), and the next
  borrower's full observation reads them before anything is vouched. Of a
  commit that writes several files the config is applied first, whatever its
  place among them, so the others are members or not by the rules it wrote.
  Removing the config is the same act with the built-in scope and no leaf.
  Any other remove calls `overlay_remove`. Both end in `chain_root`. No config or remove
  exception re-observes; both exclusion-held `ambient_root` corpus reads leave
  the write path. The splice response keeps its `wire-contract.md` §4.4
  transition fields.
- **The overlay names what it moved.** From a mark
  (`DomainCache::mark_overlay_moves`) the memo journals every path whose leaf
  differs from the mark's, with its leaf at the mark, and for the paths the own-write overlay
  wrote — a leaf set, a remove, each member a membership overlay drops — the
  leaf it wrote (`DomainCache::overlay_moves`). A write door marks at its
  settled entry root, and after each frame it records the journal restarts at
  that frame's `root_after` (`DomainCache::advance_overlay_mark`), so a
  commit's follow step (§6.7) costs what the commit wrote, never the corpus.
- **A commit's roots fold its own leaves alone.** The memo is shared: between
  a door's mark and its fold a borrow may apply the feed's pending set or a
  reader may observe, and either moves leaves the commit did not write.
  `root_after` is the leaf set at the mark with the commit's own leaves
  replaced (`DomainCache::chain_root`), under the domain at the mark or the
  one the commit wrote. The other movers stay in the memo, so the memo's root
  is then past the chain's, and the detector tells them in their own frame. A
  fold that included them would put a root on the ring that no frame's files
  explain, and the detector, finding disk at the ring's tip, would never tell
  them. The journal survives a memo the feed replaces (§6.4, a re-baseline): what
  the two memos differ in is what the swap absorbed. The
  cost is O(foreign movers since the mark), zero when there are none.
- **An overlay never outlives a newer write of the same file.** The run plane
  renames its bytes in its executor and overlays them afterwards
  (`delta_sink`). Between the two, another process can write the file and a
  borrow can absorb that leaf, which consumes its event; the overlay then puts
  the commit's older leaf over it with nothing left pending. So the hold that
  overlays folds `root_after` and then reads each member it wrote again
  (`feed::apply`): the chain and the journal keep the commit's leaf, the memo
  ends on the file's, and the detector tells the newer write in its own frame.
  A newer domain config is not folded as a leaf: it notes a loss (§6.7).
  The cost is one read of the page.
- **Write doors ride the same `DomainCache` the feed patches.** The daemon
  passes the workspace memo (`Registry::write_door_cache_within`) into each wire
  write door — an argument, not a process-wide hook. Single-record writes
  (`splice` without pins or armed middleware, `create` without birth middleware,
  `lock_write`) load, validate, check record-scoped tokens against the target
  file's live bytes on disk, and stage + fsync their temp file outside the tree
  flock. The tree flock covers the commit instant only: the door reads the
  chain's current head (`DoorPlane::chain_head`) from the resident memo without
  a cookie barrier or whole-tree observation (seeding the baseline once if the
  memo is cold), settles a primed watcher baseline if a reader already advanced
  the memo, and then commits in **one memo hold**. In that hold it applies the
  feed's pending events, reads the live bytes of every target a guard covers and
  absorbs what the memo has not seen, checks `if_root` and every scoped premise,
  re-checks the target's pre-lock loaded bytes (refusing `write_conflict`
  if the file moved, even with no token), atomically renames the pre-staged temp
  file, overlays its written leaves onto the memo and folds `root_after`. The
  memo is let go only then, so no reader can move it between check and rename;
  best-effort parent-directory durability `fsync(2)`s (deduplicated per unique
  parent directory, `docs/laws.md` § Amendment — the fsync class), `seq`, the
  Delta and the receipt follow under the flock, so disk directory syncs never
  block readers waiting on the memo. Every door commits
  this way (`splice` with or without a pin or retire, `splice_set`, `create`,
  `remove`, `lock_write`). The wait for the hold is bounded by the splice's
  admission deadline, else by 2 s, and past it the door refuses `workspace_busy`
  with nothing committed; after the rename no door waits for the memo. Temps are
  staged and fsynced before the hold; a pin that promotes an anchor takes the
  hold before that first write and stages the rest inside it. A root or folder
  premise also requires a fresh observation, made after preparation and right
  before the flock (`DoorFeed::refresh`). The feed barrier and any floor run
  outside the flock. Under the flock, on an ordered live feed, the door runs
  one bounded vouched probe (`DoorFeed::vouch_wide`, capped at `DETECT_CADENCE`)
  so events emitted after `refresh` have landed in the memo before the hold;
  on a miss the door drops the flock and refreshes once more outside it. An
  edit to another file when no ordered live feed can vouch for it (no live
  feed, an unordered stream such as macOS without the helper, a directory the
  watcher does not cover, or a feed that stays unvouchable across the bounded
  retry) is seen up to that observation: one made after the observation passed
  it and before the rename is outside the guard, unless it is to a target of
  the write. A file-only write checks live record bytes
  without that extra observation. The run plane's delta-mint bracket
  keeps `Registry::door_observation` so bash steps between targets remain
  separated from run frames. In-process callers with no registry fall back to a
  process-local map, still live-observing every door entry. The watcher notes
  loss on that cache's `FeedGen` cell, so a mid-read fence can fire.
- **Foreign changes arrive through the feed (§6.4)** and mark touched nodes
  dirty; folds recompute lazily on demand — maintenance cost follows change,
  never corpus size (requirement 1).
- **Memory:** ~10 MB at 30k members (estimated, never measured); full fold from
  known leaves 12.1 ms; build-from-scratch stays the 1.45 s cold baseline
  (rare, §6.5).

### 6.2 The watermark trust close — the full stable-read protocol

The engine trusts a cached leaf digest only where this protocol says it may.
`StatKey` alone can miss a same-instant, same-size, in-place write. The close
is git's racy-clean rule, adopted as law; acceptance: a same-tick same-size
in-place edit still refuses.

1. The leaf memo carries an **observation watermark**; a leaf with mtime at or
   after it is re-read before its digest is trusted, or its memo entry is
   deliberately spoiled.
2. A **per-backend timestamp-granularity calibration probe** runs at workspace
   open: the comparison unit is measured, never assumed.
3. Reads **open without following links**, with an fstat identity check before
   and after the byte read; identity moved mid-read ⇒ discard and re-read. The
   no-follow walk is a directory-fd `openat(O_NOFOLLOW)` per component **from
   the workspace root down**: every component below the root refuses a symlink.
   The open never waits: a pipe, a socket or a device under a member's name is
   no member, and is refused — both on the no-follow walk (`open_nofollow`) and
   on named, domain-config, and write-lock reads (`read_regular_nonblock`,
   which keeps following symlinks to regular files while refusing any
   non-regular target with `ENXIO`).
   The root — trust anchor, not member — opens as the caller named it, symlinks
   in its own prefix followed; production roots are canonical at bind
   (`workspace::canonicalize`).
4. An **event-generation fence** brackets the read: a feed event landing during
   the read re-classifies it instead of admitting a torn observation.
5. A **still-open in-place writer** is suspect until its identity settles.
6. **Unknown capability or event loss puts guard currency in a loud untrusted
   state** — never silent trust.

### 6.3 Stamps — `last_seq`, instance-bound

A stamp answers "did anything under this node change?" without re-folding the
subtree.

- Each node carries `last_seq` = the highest journal seq beneath it, kept by
  the same guarded write path as the digests: the hash instrument audits the
  stamps.
- Fast path: a subtree is untouched iff its `last_seq` ≤ the token's seq — one
  node read, O(1). Legal only while the event stream can vouch (§6.4); else the
  §6.2 extent refresh is the floor.
- **Stamps are instance-bound:** ring seq is per-daemon-epoch and rings are
  idle-reaped, so a compare across a reap or restart could false-pass
  "untouched". Stamps and stamp-bearing tokens carry the tree instance id; a
  mismatch degrades to the content-fold compare — epoch-free, history-free.
- **Hash tokens are epoch-free; cursors are not.** A content-hash guard token
  survives daemon restart; cursors stay in the delta plane. Advisory
  `{instance, seq}` hints may ride premises, and the engine answers identically
  without them.
- **Stamps never answer for the dead:** a deleted or renamed-away path has no
  node to carry a stamp. Delete visibility comes from journal frames while the
  journal lives; past the ring's horizon it is cursor-too-old — re-derive, not
  a stamped guess.

### 6.4 Feeding the tree — the event feed and the rescan ladder

The tree must learn about changes the engine did not make; the event source is
engine-side.

- **The engine owns its senses.** One kernel file watcher per workspace
  (FSEvents on macOS, inotify on Linux), owned by the engine process, never a
  client. The reasons: a dead cross-process feed is indistinguishable from a
  quiet corpus; the engine holds workspaces the daemon never tracks (CLI lane,
  ad-hoc repos, CI fixtures); and the currency proof must ride the same stream
  that feeds the tree.
- **Write-side events only.** The watch arms the events that can carry a
  change: create, delete, data modify, close-after-write, rename, attribute
  change. A read arms nothing. On inotify every armed event takes a slot in a
  bounded kernel queue (16,384 by default), and an open would cost one slot per
  file read and two per directory listed, so one tree-wide reader (`find`,
  `git status`, a grep over the root) would overflow it into the full-sweep
  rung below without moving a byte. The upstream inotify backend arms opens
  unconditionally, so the workspace consumes it through `vendor/notify`, which
  changes: it drops `IN_OPEN` from the watch mask; it arms a new, moved-in, or
  permission-restored directory's subtree before delivering the batch that
  carries that event (the new-directory row of the rescan ladder below); it
  tracks incomplete directory watches (`incomplete_watches`) and tags re-armed
  metadata transitions (`INOTIFY_REARMED_INFO`) and `IN_ISDIR` directory
  renames (`INOTIFY_DIR_INFO`); it tells the set of unwatched directories in
  the stream and arms them again on request (`INOTIFY_UNWATCHED_INFO`, the
  unwatched subtree below); and it drops a removed directory's watches
  at the cost of that directory's own subtree, where upstream scans every
  watch in the root per removed directory. A git repack that prunes a few
  hundred object directories under a root of 130k watched directories
  otherwise holds the watcher thread for seconds, past the cookie bound, into
  the cookie-timeout collapse.
- **A client daemon's journal is a legal additional feed** where it already
  watches — an opportunistic dirty-path hint, never an instrument a guard or
  currency answer depends on.
- **Guard correctness consults neither journal nor watcher.** The guard is a
  live fold over the named premise through the watermarked memo (§6.2), so the
  journal's vacuous windows — unjournaled external edits, idle-reaped rings, a
  seq reset on restart — cannot touch it. No premise consults the journal
  (§4.3.1's consistency law).
- **Watcher lifecycle:** the kernel feed lives with the workspace
  registration. An idle-reaped engine keeps it; events accumulate in a
  registry-held dirty set that the next warm applies — O(dirty), never
  O(corpus). A live subscription protects the ring's instance, sequence,
  retained frames and watcher identity, together with the feed and memo
  needed to advance it. It does not protect member bodies or parse trees
  from the document budget below. Whole-workspace budget eviction remains
  available for unsubscribed roots; their next warm pays a full walk and
  their registration survives.
- **The cold entry.** A workspace with no resident memo enters cold at its
  next borrow: the watcher is armed first, then the memo is restored from its
  §6.5 checkpoint or created empty, and the two are published together. The
  arm and the restore run outside every registry-map lock, since on inotify
  the recursive arm adds one watch per directory and takes minutes on a large
  root, and the restore's pre-serve pass stats every member. An operation on
  another workspace never waits on them. A borrower of the same workspace
  waits for its entry, so no operation observes a memo that has no feed
  behind it. The write door waits within its budget and refuses
  `workspace_busy` past it; a door that finds no entry running leads one, as
  it led the cold fill before. One entry runs per workspace, so one watcher
  is armed. An `unregister` or a budget eviction that lands during an entry
  cancels it, and the entry then publishes neither the feed nor the memo.
  After an `unregister`, a borrower that waited on the entry takes a private
  memo; after an eviction the registration survives and it enters afresh,
  except a write door, which refuses rather than lead the arm it waited on.
  A sticky failed start arms nothing on a later entry.
- **A memo from before an eviction.** A reader or detect cycle that borrowed a
  memo before an eviction keeps it privately, and the next cold entry publishes
  another memo with a feed of its own. A feed hands its events over once, so
  they go to the memo it reports to and to no other: a guard-grade
  `door_observation` on a private memo has no feed and walks the disk, and a
  guard on the whole tree is refused `workspace_busy` there. Every write door
  and run resolves `(ring, memo)` as one published pair and fills a cold memo
  before `.meridian/write.lock`, and checks under the flock that the pair is
  still published (`is_published_pair`) and that the published memo's workspace
  root `(dev, ino)` has not been retired or replaced on disk (whether under a
  live feed — guarded or unguarded — or under a failed feed), refusing
  `workspace_busy` with no cold entry and no corpus walk under the flock if an
  eviction, idle reap, or outside root replacement invalidated either half
  meanwhile (`RingSink::opening` rejects before `take_in_live` and releases its
  door pin on refusal; `RingSink::prepare_pair` falls through to a fresh pair
  outside the flock on the same condition); `WorkspaceRing::prime` checks the
  published pair under the flock so a subscribe overlapping an eviction never
  primes from a dropped memo. Every published-cache lock and apply goes through
  one borrow-point rule (`CheckedRoot`, minted only by
  `require_published_cache_root` — verifying published membership, live-feed
  status, Unix `memo_root_ids`/`dir_identity`, and non-Unix directory presence,
  collapsing any live feed via `force_lose_root` on mismatch): `lock_published_memo`,
  `apply_pending_and_lock_checked` (checking `CheckedRoot::still_matches` under
  `Mutex<DomainCache>` before every `enter_unlisted`, `Sweep`, `Rebaseline`,
  `commit_paths_apply`, or empty-pending return so zero post-swap bytes ever
  commit into an old-root cache), `published_pair_pinned`/`pin_published_pair`,
  published floor-sweep commits (`door_floor_sweep` / `run_unlocked_floor_sweep_until`
  distinguishing still-published replaced caches from evicted private handles),
  and handover `drain_checked`/`publish_staged_checked`/`reconcile_seen_checked`
  (checking `require_published_prime_root` before every drain including
  `flush_drain_only` and verifying `CheckedRoot::still_matches` and
  `CheckedRoot::matches_ring_root` against the ring's primed Unix `(dev, ino)`
  `RingState::root_id` inside `state_to_push` before mutating ring/watch, so a
  concurrent warm on a replacement root `R2` can never pair an `R1` ring and
  its `holes`/`debt` with `CheckedRoot(R2)` or drain `R1` debt off `R2`'s disk).
  On an already-replaced root (`R1 -> R2`), two-phase transition separates
  abandoning dead `R1` state from adopting `R2`: (1) abandoning unrecoverable
  `R1` open holes (`RootRing::skip_unread` so subscribers see an
  `OutsideHistory` resync gap) and `watch.debt` (`WatchState::clear_all_debt`,
  preserving `debt ⊆ behind` and retiring handles off-lock) runs ONLY while
  holding `.meridian/write.lock` AND `ring.state` (`state_to_push`), keeping
  `state.root_id` at `Some(I1)` until `state.watch` itself settles or reconciles
  onto `R2` so `probe_subscribed_vouch` (which checks `ring.root_id_matches(&checked)`
  against the primed ring) never answers `Vouched` while `watch` still holds `R1`;
  (2) `state.root_id = Some(I2)` commits ONLY inside the same `state_to_push` /
  `state` critical section that advances or verifies `state.watch` onto an `R2`
  observation across `WorkspaceRing::settle`, `cycle_locked(Work::Tell)`,
  `prepare_unvouchable_unquiesced`, `cycle_inner`, and `sync_baseline_silent`
  (every quiet adoption arm verifies `state.watch.stands_at(&memo_root, &memo_scope)`
  under that same `state` lock, including `WorkspaceRing::settle`'s `None` arm
  when `baseline == None` races a prime or `root_id` differs;
  `WorkspaceRing::settle` checks `root_id` adoption preconditions BEFORE
  `take_scope` mutates `WatchState` or prunes debt in `ScopeOnly`, `settle_on`,
  and `settle_on_moved`, returning `Err(WouldBlock)` if `state.watch.root().is_some()`
  and `state.root_id` cannot be adopted onto `checked.root_id()`;
  `sync_baseline_silent` falls through to the slow path when
  `!disk_matches_ring_root`; priming in `prime_beside` and
  `cycle_locked(Work::Prime)` stamps `state.root_id` strictly from a
  `CheckedRoot` minted by `lock_published_memo`, never falling back to live-disk
  `dir_identity`; all priming attempts in `cycle_unless(was_unprimed)` share one
  cumulative queueing-wait / retry budget `wait_remaining = self.prime_budget`
  (no budget multiplication across retries: `wait_remaining` debits BOTH
  `door_observation`'s sequential queueing waits — `cookie_barrier`,
  `feed.lock_apply`, and `fs::lock_within` waits in `apply_pending_and_lock`
  and `door_floor_sweep` — AND `WriteLock::acquire_within` wait time, while
  off-lock O(corpus) walks (`run_rebaseline_off_lock`, `read_paths_off_lock`,
  `prep.run_retaining`) and `PrimeSnapshot` captures are never charged against
  `wait_remaining` so large trees keep full queueing budget and attempt-1
  mover-race retries; `attempt > 0` bounds `door_observation` by
  `wait_remaining.min(DOOR_COOKIE_TIMEOUT)` with `doubt_on_timeout = false`
  (`cookie_probe`, so a truncated retry budget never collapses a healthy shared
  feed or arms `COOKIE_HOLDOFF`) and `WriteLock::acquire_within` by
  `wait_remaining`, while `attempt == 0` keeps `DOOR_COOKIE_TIMEOUT`
  (`doubt_on_timeout = true`) and tries
  non-blocking flock first so zero/tight `prime_budget` stays non-failing when
  uncontended); each attempt pins
  `attempt_checked = require_published_cache_root` (checking
  `is_published_prime_pair` before `door_observation` so a detached/replaced
  memo retries immediately without a wasted floor sweep) and carries that
  pinned `CheckedRoot` across backstop, `door_observation`, `PrimeSnapshot::take*`,
  and `cycle_locked(Work::Prime)`; across all attempts (attempt 0 included),
  `domain_cache_for_ring` `IoError` maps to `WorkspaceBusy` on root-invalid,
  mid-prime root change/disappearance (`pre_cache_root` changed), or retry
  `NotFound` (`attempt > 0`), while an already-deleted workspace on attempt 0
  preserves `IoError(NotFound)` per PR #634 R4 P1 #3;
  `door_observation` transient busy (`WouldBlock`/`TimedOut`/`ConnectionAborted`)
  maps to `WorkspaceBusy` on an intact pair while root absence/swap/detachment/invalidation
  retires stale state and retries on `R2` while `!wait_remaining.is_zero()`
  (or returns `WorkspaceBusy`), `PrimeSnapshot::take*` on `Err` evaluates
  `absent`, `swapped` (`!attempt_checked.still_matches || !is_published_prime_pair`),
  and `retire_if_published_root_invalid` unconditionally (never short-circuited)
  so completed `R1 -> R2` swaps retire stale state and retry on `R2` while wait
  budget remains (or return `WorkspaceBusy` on swap gap / budget exhaustion,
  returning `IoError` only on intact-root faults), `cycle_locked(Work::Prime)`
  `WriteLock::acquire_within` `WouldBlock` calls `retire_if_published_root_invalid`
  before returning `Ok(unpublished(work))` while `NotFound`/root-invalid/swapped
  retires stale state and returns `Locked::StalePair`, terminal `StalePair` /
  budget-exhausted exits also call `retire_if_published_root_invalid`, and on a
  mover race or
  root swap where `wire_serve::watch::prime` leaves the watch unprimed,
  `cycle_locked` drops `.meridian/write.lock` immediately and returns
  `Locked::PrimeRaced` or `Locked::StalePair` so priming re-observes and
  re-captures `PrimeSnapshot` off-lock (never walking the full corpus under
  `.meridian/write.lock`); `reconcile_seen` refuses unprimed or mismatched
  rings and re-verifies `matches_checked` after its off-lock mover disk walk
  before publishing; handover `acquire_handover_write_lock` and
  `map_prep_obs_err` evaluate `retire_if_published_root_invalid` unconditionally
  (even on `WouldBlock`/`TimedOut`/`ConnectionAborted`) and compare
  `pre_root_id` and the expected `CheckedRoot` (with `try_abandon_replaced_root_under_flock` /
  `try_abandon_replaced_root_under_flock_within` retiring stale invalid published
  caches pre-flock and checking live `R2` via `LiveOnly`, not stale `R1`, so a
  persistent fault on a stable `R2` still surfaces `IoError` for `skipped_io` in
  both phase-1 `prepare_unvouchable_unquiesced` and phase-2 `flush_drain_only`) so `NotFound`, an
  invalid published root, or a concurrent `R2` re-publication maps to
  `WorkspaceBusy` after retiring/collapsing any live feed rather than leaking
  `IoError` into handover `skipped_io`).
  Steady-state `drain_inner` (`checked == None`) pins `snapshotted_root_id` /
  `behind_root_id` (`is_some()`) when reading a hole or `behind` and enforces
  BOTH `state.root_id == pinned` and live disk identity before `watch::fill`,
  debt frame emission, `clear_debt`, or `watch::absorb`, never draining `R1`
  holes or debt off `R2`'s disk or into an adopted `R2` ring.
  Across Unix flocks on distinct directory inodes (`L1` on `R1.old` vs `L2` on
  `R2`), `RootRing::advance` drops frames with `seq <= evicted`,
  `RootRing::trim` keeps `evicted` monotone, `WorkspaceRing::advance` enforces
  `seq_at_or_above` before `WatchState::follow_blind` and `RootRing::advance`,
  `RingSink::opening` captures `door_root_id` and threads it into
  `RingSink::committed`, and `WorkspaceRing::record` enforces `seq_at_or_above`,
  fails closed on Unix when `state.watch.root().is_some()` and
  `door_root_id.is_none() || door_root_id != state.root_id`, and verifies live
  disk `dir_identity(&ws_root.0) == door_root_id` so a late `R1` door neither
  corrupts `RootRing` nor rewinds `WatchState` back onto `R1` (including during
  Phase 1 before `R2` adopts `state.root_id`). `cache_within(apply_feed=true)` never returns an unapplied `Trusted`
  detached cache with `applied == None` (whether from concurrent eviction or
  unregister, a rival `FeedSlot::Failed` retirement, or mid-apply detachment):
  it locks the cache (propagating lock timeouts or caller-gone errors rather
  than swallowing them in `mark_retired_cache_untrusted`), marks it untrusted,
  unbinds stale stamps, and reports `Some(Applied::Sweep(MissedEvent))`, while
  `vouched_quiet` / `vouched_quiet_within` / `vouched_quiet_under` re-verify
  `CheckedRoot` under `Mutex<DomainCache>` before answering quiet.
- **The currency barrier (the cookie).** A guard-grade currency question writes
  its own sentinel, `.meridian/cookies/<token>-<serial>`, and waits for it to
  return through the ordered event stream. `Seen` — ordered delivery of all
  the kernel captured, no capture-gap doubt open, every unwatched subtree
  looked at (below) — proves that earlier changes are folded in, in O(1) while
  a watch covers every directory. The proof rests on the sighting naming the barrier it
  answers: a sighting is an event on one of this feed's sentinel paths, and its
  serial is read from that path, never from the file's bytes. One sentinel
  write raises more than one event (create, data modify, close-after-write),
  and every one of them was raised after its barrier began, so any of them
  vouches exactly that barrier and the ones before it. A file shared between
  barriers could not: an earlier barrier's trailing event, reading a later
  barrier's serial from the bytes, would vouch the later barrier before the
  events queued between them were delivered. The token is the process id and
  a random per-feed nonce, so two engines on one workspace (a restart overlap,
  a second process) never vouch each other, and a reused pid after a crash
  cannot match a leftover; a sentinel carrying another token, and the removal
  of any sentinel, is no sighting and tells nothing. Each barrier removes its
  own sentinel when it returns; a crash or a failed removal leaves a sentinel
  behind, one per barrier then in flight, and no feed reads it again. The
  feed creates `.meridian/cookies/` before it arms the watch, so no sentinel
  lands in a directory the watch has not yet armed. The feed and every barrier
  keep a `.gitignore` of `*` in that directory, written when absent and never
  rewritten, so a git walk of the workspace (`git add -A`, `git status`) never
  lists a sentinel: git stats each untracked entry it lists, and a sentinel
  its barrier removed between git's directory read and that stat fails the
  walk with `fatal: unable to stat`. The ignore file carries no token, so an
  event on it is no sighting. A non-member-candidate
  path that can hide members and is not enumerated (the new-directory row of
  the rescan ladder below) is a missed-event: `Seen` is then illegal, and the
  barrier answers unproven at once, without spending the cookie timeout. So
  does a barrier already waiting when the feed collapses, whichever caller
  takes the doubt first: the feed counts its collapses, a take clears the
  doubt and not the count, and a barrier compares the count it read before it
  wrote its sentinel. An enumerated directory create opens no doubt: its
  children are hints in the dirty set, and the watch covered the directory
  before the enumeration ran.
  On inotify the recursive walk prunes dot-prefixed directories, so
  `.meridian/cookies/` carries its own direct watch, re-armed by the next
  barrier when that directory is removed, renamed or recreated, and after a
  queue overflow, which may have dropped that removal. The re-arm covers the
  cookie directory only, never the root. A workspace root that is itself
  removed or renamed is a root no watch covers: its own delete-self or
  move-self event says so, and when that event is lost, the re-arm finds it
  first by asking the kernel whether the root's watch still covers the inode
  the root's path names now (a re-added watch returns the same descriptor
  exactly then; an inode number freed by `rm -rf` can name the next `mkdir`,
  a descriptor cannot). A root replaced between arming the root watch and
  arming the cookie watch is caught the same way when the feed starts. The
  feed then collapses as a missed-event once, and every later barrier on it,
  a waiting one included, answers unproven at once and re-arms nothing. Every
  vouched observation (`door_observation_as`, `door_observation_probe` /
  `door_observation_vouched`, `door_observation_vouched_strict`, and
  `probe_subscribed_vouch`) enters through the same `CheckedRoot` borrow-point
  rule (`apply_pending_and_lock_checked` / `lock_published_memo`, collapsing
  any live feed via `force_lose_root` when `memo_root_ids` is missing or
  disagrees with disk) and re-verifies `detect_root_lost()` and
  `CheckedRoot::still_matches` under `Mutex<DomainCache>` before committing or
  vouching, so a root replacement whose `DELETE_SELF` was dropped or that
  landed after a cookie sighting never vouches or mutates the dead root;
  `door_observation_as` skips `apply_pending_and_lock` when `require_published_cache_root`
  already fails at entry and returns `WouldBlock` (or retires via
  `retire_replaced_door_cache`) rather than sweeping an already-vouched
  evicted cache or a dead published root. A
  cookie armed inside the replaced root would return through the stream and
  vouch a root whose member events nothing captures. The registry retires
  that feed at the next borrow, with the workspace's memo and checkpoint (the
  journal never saw the replacement), so the borrow after it takes the cold
  entry and arms a fresh watch on the root now at the path. The borrow that
  retires keeps the retired memo privately, so memo state that goes with a
  served root is read from the memo that root's currency pass refreshed: the
  warm rebuild takes its leaf delta and minted root from that memo, never
  from one it borrowed apart from the pass, which can be the retired memo
  still carrying the old root's leaves. The resident engine stays as the
  incremental prior; a leaf delta against the new root's leaf set re-parses
  every member that differs. The dot-prefixed cookie path is
  outside the hash domain by the standing `wire-contract.md` §12.1 floor, so it
  can never move the root or break a held token; a cookie inside the hash
  domain is refused.
- **The unwatched subtree.** On inotify a directory without a watch raises no
  event for what changes in it, and the kernel can refuse one after the feed
  started: the user's watch limit (`ENOSPC`), or a directory that cannot be
  listed. A sighted cookie proves the order of what was captured, so it says
  nothing about such a directory, and neither does a sweep: it settles what
  the directory held then, not the next edit. The feed therefore vouches for
  no unwatched directory. `vendor/notify` keeps the set of them, topmost
  directories only, and tells the whole set in the event stream
  (`INOTIFY_UNWATCHED_INFO`) whenever it changed, ahead of the events and
  errors of the same step, so a barrier that sights its cookie knows every
  gap older than the cookie. It then looks at each of them before it answers
  `Seen`: it lists and stats the files under it and compares them with what
  the memo and the `.base` and exclusion planes hold there now. Never with an
  earlier look alone: a write door, a sweep or a plane's walk can move those
  between two looks, and a directory moved away and back leaves two looks
  equal. For the memo, each member's leaf digest is compared under the memo
  lock before the take, and a member listed with other bytes, listed and not
  held, or held and not listed enters the dirty set, as an event would have
  entered it. A plane that stands at its latest count and holds under the
  directory exactly what the look found is confirmed; any other verifies what
  it holds there. Either way its count moves past a walk still running, whose
  older answer is then refused. The previous
  look spares bytes only: a file is not read again when its stat is equal and
  its newest stamp was more than 2 s older than the sentinel's then, and the
  bytes were read from the file that stat names. A directory that
  leaves the set gets one more look, for what changed before its watch armed.
  A directory inside an unwatched one that newly refuses to be listed is a
  missed-event.
  - *A departure is older than the disk.* When a removal or a rename away is
    read, its path can hold a directory again that an earlier step armed: an
    exchange of two directories names one of them as arrived first and as
    departed after, and an overflow loses the create behind a removal. So the
    disk decides. A watch that is still the kernel's watch on the directory at
    the path stays, with the records under it. Where a directory above cannot be
    searched the disk says nothing: the watch stays and the path is unwatched
    until it can be read. Any other goes, and a directory
    there now is armed and enumerated as a re-armed one, ahead of the events of
    the same step. An unmount is a departure too: the kernel drops every watch
    on the filesystem that left, and the directory it covered is armed. A mount
    placed over a watched directory raises nothing, so what it brings is served
    from the next sweep on, and its edits are not heard.
  - *Cost.* One listing per directory and one `stat` per file under the
    unwatched directories, per barrier, plus the bytes of each file that
    changed since the last look or is younger than 2 s. It
    grows with the unwatched part of the tree, not with the workspace. The
    look shares the barrier's deadline — both waiting for an in-flight look
    and walking the unwatched directories. If the deadline expires before the
    look finishes, settled digests already read are kept apart from the last
    finished look so a cold look longer than the barrier timeout warms
    incrementally across barriers without tainting plane comparisons, and the
    barrier answers `Unproven` without opening a doubt or cookie holdoff, so a
    probe under the write flock (`DETECT_CADENCE`) releases the lock in time
    and an unlocked caller falls through to the parallel floor sweep. A watch
    refused at the limit opens no doubt of its own, so it sends no answer to
    the floor. Where the workspace root itself is in the set, a look would be
    the whole sweep: the barrier answers unproven at once and the floor
    answers, until the root is armed again, which is a missed-event once. A
    kernel queue overflow puts the root there: the lost events can hold a
    directory's create, which nobody then armed, so the tree is walked and
    armed again before the feed vouches for any of it.
  - *The way back.* A barrier that finds the set non-empty asks the watcher to
    arm it again, at most once per 10 s. Where the limit still refuses, that
    costs one failed watch.
  - The prewarm quiet check asks no barrier and learns of a change there from
    the next barrier or from the backstop. The detect pre-check
    (`vouched_quiet_under`) does not skip while unwatched directories are owed
    — paced by ten times the last look's duration so small unwatched subtrees
    deliver subscriber frames at `DETECT_CADENCE` while large ones bound their
    CPU share, and an unwatched root triggers its re-arm request without
    waiting for the backstop. An ordinary detect cycle gives its unlocked
    probe `DOOR_COOKIE_TIMEOUT` while keeping `DETECT_CADENCE` under the write
    flock; when the kernel cookie was sighted and only the unwatched look ran
    out of time, watched-directory events still fold and staged frames still
    publish (leaving `watch.unread` uncleared).
- **The stream that can vouch.** `Seen` is a proof only where the stream
  hands the engine events in the order the kernel raised them. inotify does:
  one queue per watch instance, read in order. FSEvents does not. Its kernel
  queue is ordered, but `fseventsd`, the daemon between that queue and every
  client stream, can deliver an entry for a path ahead of the entries for
  events the kernel raised before it. A new sentinel's entry then arrives
  alone in a callback batch, or first in its batch, while the entries of
  writes that completed before the sentinel existed are still to come; it
  can carry the created flag, and an event id lower than theirs. A barrier
  takes that entry for a sighting and answers `Seen` over a dirty set
  that lacks those writes, and the vouch that follows serves the root from
  before them. Measured on macOS 26.7 with `tools/fsevents-order/`, which
  holds the probe that shows the reordering and the kernel-queue tap that
  shows the kernel's own order beside it: one barrier in about 60,000 with
  three streams open at once, one in about 5,000 with six. No rule over the
  sentinel's own entries closes the gap: requiring the created flag and
  creating the sentinel empty both leave it open, admitting a callback batch
  atomically does not help because the early entry is as often in an earlier
  batch, and `FSEventStreamFlushSync` returns before the daemon has
  delivered the events it had not yet read. So a `Seen` on FSEvents is a
  measured bound, not a proof, and the sound answer there is the §6.2
  extent-refresh floor. The engine takes it wherever a guard is decided or
  a baseline is set: the write door's observation, the priming cycle and
  the backstop cycle ask no barrier on FSEvents, write no sentinel, and
  make a floor pass (§6.7, what a floor pass costs). A read does not: a
  floor pass per read costs more than the bound it would close. A read
  keeps the vouch for the corpus token and checks the one document it names
  against disk (§6.7, the named document). On FSEvents a read therefore
  guarantees this much: the document at the path the request names, and a
  mint scoped to one file, are never older than a write that completed
  before the request began; `corpus_fingerprint`, a folder or root mint,
  name resolution and `sql` rows are current to the measured bound. A
  premise minted at that bound is re-checked by the write door at door
  grade, so a stale one refuses and never lands a write.
- **The ordered source on macOS.** The kernel queue behind `fseventsd` is
  ordered, and `/dev/fsevents` hands it to a root watcher as raised. Where
  `mrd-fsevents-helper` runs, a feed that qualifies takes its events from the
  helper and discards the FSEvents stream's. A barrier there writes no
  sentinel; it asks the helper for a fence, which the helper sends behind an
  event of its own. `Seen` is then a proof, every consumer asks the barrier
  as on inotify, and the named-document check does not run. A feed has one source at a time, and each change of source is a
  missed-event collapse, so one floor pass covers the hand-over. A loss
  report from the helper is a kernel event overflow. On that source a
  completed write is one whose descriptor is closed, because that is when the
  kernel raises the content event. Without the helper, or once a subscription
  ends, the feed is on the FSEvents stream and the paragraph above holds
  unchanged. The helper's privilege, socket and records, how a feed
  qualifies, and what sends it back: `fsevents-helper.md`.
- **The base-plane count.** Beside the md dirty set, the feed keeps one
  counter of events that can move a `.base` member, and every doubt collapse
  advances it too (the event classes: `base-projection.md` §7). It holds no
  paths and gates no md read. Its one consumer is the daemon's `.base` walk,
  which is kept only when it listed and read everything and is reused only
  under a `Seen` barrier and an unmoved count, so the count inherits exactly
  the barrier's guarantee and its capture gap.
- **The rescan ladder — every cause named, throttled:**

| Cause | Response |
|---|---|
| kernel event overflow | mark-all-dirty; the next pass is the full stat sweep (160 ms warm, measured). Losses that arrive before that pass share it. The planes beside the md memo re-check the directories the memo already lists (`base-projection.md` §7). The log line names the source: the kernel's own queue, the helper's loss record, or the dirty set's cap. On inotify the root is then unwatched until it is walked and armed again (the unwatched subtree, above) |
| an FSEvents event that asks for a scan of one directory (`MustScanSubDirs`, with no dropped flag) | events under it were folded into it, and nothing outside it is in doubt: the directory is a departed prefix and a new one at once, so its cached members are re-verified and its entries enumerated, under the cap and the refusals of the row below. The root itself, a directory above it, or a refusal is the overflow row, and so is the cookie directory or `.meridian` above it: a sentinel's event may be among the folded, and a barrier waiting for it is answered `Unproven` at once instead of at its deadline. A dropped flag is the overflow row whatever the path |
| a new directory (or other hideable non-member) | a directory create is enumerated (capped): its member candidates enter the dirty set as hints, which also covers a tree that arrived whole (a clone) with no child events, and later children raise their own. What the memo and the planes already hold under it is verified again: a sweep or a write door can have read a file there that left before the watch, and nothing told of it. The enumeration is complete only if every child lands either before it runs or after the watch covers the directory. FSEvents watches one path-prefix stream with no per-directory arm, so that holds by construction. inotify arms per directory, and upstream notify arms a new directory only after delivering the batch that carries its create, so a child landing between the enumeration and the arm would raise nothing; `vendor/notify` therefore arms a created, moved-in (`MOVED_TO\|ISDIR`), or permission-restored (`IN_ATTRIB\|ISDIR` on an unwatched or incomplete directory, tagged `INOTIFY_REARMED_INFO`) directory's whole subtree before it delivers that batch, continuing across healthy sibling subtrees on per-subdirectory errors and delivering any arm failure on a still-existing directory as a watcher error, which is a missed-event, except a watch refused at the limit: that directory is in the unwatched set (the unwatched subtree, above). On inotify, `MOVED_TO\|ISDIR` and re-armed `IN_ATTRIB\|ISDIR` enumerate the destination subtree up to the cap; a walkable `IN_ATTRIB\|ISDIR` on an already-watched directory passes without collapsing (an unwalkable `chmod 000` or `r--` still collapses and records the directory incomplete); and a directory removal (`Remove(Folder)`) or rename-away (`MOVED_FROM\|ISDIR`, tagged `INOTIFY_DIR_INFO`) records the departed prefix (`removed_prefixes`) so `feed::apply` drops cached members under `DomainCache::members_under(prefix)` without a full sweep (capped at `DIRTY_CAP`, checking `meridian/domain.md` and reading no symlinks). On FSEvents, a directory renamed into the tree still collapses (children carry no events), and a metadata change collapses only when the walk cannot pass through the directory (not listable or not searchable). Any create, rename-in, or re-arm that cannot be listed/searched, contains a hideable symlink, or exceeds the cap collapses too. Every other hideable path marks all dirty under missed-event, and the next pass is the full stat sweep |
| a dirty path that cannot be read and is not absent | no digest can be derived; the memo keeps its baseline, so a write door that already took its chain head can still commit, and the next pass is the full stat sweep, which reads the path or refuses naming it |
| watcher instance change | one labeled re-baseline (1.45 s cold / 160 ms warm, measured) |

  FSEvents and the helper say neither which side of a rename a path is, so a
  renamed path that is gone or replaced by a file (and a `Remove(Any)` in the
  same states) is a departed prefix unless the event carries the plain-file
  node kind (`FSEVENT_FILE_INFO` on FSEvents, `wire::Node::File` on the
  helper): plain-file atomic saves spend no prefix slot, while a directory
  moved out (even if replaced by a file before admission) still drops its
  members.
  A row that records a prefix checks that directory as a whole, and can meet a
  sweep that is still running and has read a file there which is gone since and
  which no event names. The apply then also lists each prefix that is a
  directory now for its markdown members (skipping symlinks as the domain walk
  does, refusing unreadable/unsearchable directories and non-UTF-8 names,
  bounded by a take-wide entry budget and `DIRTY_CAP` distinct pages across the
  take's paths, held members and listed files), and once the whole take is
  applied the sweep's commit leaves everything under it to that check and
  brings the rest. An apply that gives up on a loss takes nothing from the
  sweep: it answers with what it read, unvouched.
  The watcher never restarts across a rescan; a rebuilt index commits by swap.
  Self-echo dedupe is a cost saving only: overlay idempotence is the
  correctness. Closing a taken sweep-rung doubt (or a failed re-baseline)
  notes a fresh event loss under the memo lock so no sweep that started before
  the take can absorb it; the first full sweep started after the take observes
  every edit that arrived while the doubt was open and absorbs both losses in
  one pass. Likewise, when a cold memo (no observation baseline yet) takes
  dirty paths, removed prefixes, or an unwatched look while its first unlocked
  sweep is in flight, it notes a fresh event loss rather than forcing the cold
  sweep to retry: the first sweep still commits and warms the memo, but guard
  currency stays untrusted so the next pass runs one warm sweep and absorbs
  every concurrent change. On a warm memo, each unwatched directory look stamps
  both its start (`started_at`, before listing disk) and its finish
  (`finished_at`, after listing disk) in `ObservationOrder`, and unlocked
  `removed_prefixes` applies likewise span `[snap_order, commit_order]`. When
  unwatched looks are queued, `apply_pending_and_lock_inner` holds
  `Mutex<DomainCache>` across `enter_unlisted`, `feed.take()`, and either
  `Pending::Clean`'s prefix notes or attempt 0's `prepare_paths_apply`, closing
  the unlocked TOCTOU gap. Across off-lock disk I/O in
  `apply_paths_unlocked_inner`, the drained listings stay attached to the apply:
  `PendingRollback` restores them into `unwatched.looked` (without overwriting
  a newer look) on `WouldBlock`, caller departure, or `skip_on_pending_loss`,
  and `CommitPathsOutcome::Retry` (when an older sweep committed while
  off-lock) re-compares them against the post-sweep memo under the same lock
  hold, advances the unwatched epoch (`bump_epoch`), and merges any
  newly-differing paths into the retry batch (escalating to `Overflow` past
  `DIRTY_CAP` counting both paths and `kept_prefixes`), while open doubt, cap
  overflow, unreadable member, or domain-config escalations still never note
  the prefix. An incomplete unwatched listing whose `shut` set contains any
  directory not pruned by `memo.overlay_scope().domain.prunes_dir(d)` (e.g. an
  in-domain `EACCES`/`EMFILE` directory, or an un-scoped memo) never suppresses
  an in-flight sweep via `note_concurrent_prefix_window`; instead it always
  notes a fresh event loss (`unwatched-look-shut`) so an in-flight sweep keeps
  its complete reads under the prefix while guard currency stays `Untrusted`
  (and a quiet memo with no sweep in flight never vouches an incomplete
  in-domain listing as `Trusted`). When every directory in `shut` is pruned by
  the active domain scope, no loss is noted and the prefix window is recorded
  normally so custom-ignored unreadable directories never defeat O(1) vouching.
  Against an in-flight unlocked sweep spanning read interval
  `[S.started_order, S.finished_order]`: `S.finished_order < L.started_at`
  suppresses the prefix so the older sweep cannot resurrect deleted files or
  revert edits; `S.started_order >= L.finished_at` ignores the prefix so the
  newer sweep keeps every fresher read as `Trusted`; and an overlapping window
  (`S.started_order < L.finished_at && S.finished_order >= L.started_at`)
  strips `out.fresh_dirs` under the prefix, keeps the sweep's reads, and notes
  `unwatched-look-overlapped-sweep` only when the sweep and the post-look memo
  disagree under that prefix (a vanished path still present in the memo, a
  moved leaf whose digest differs from the memo's, or a concurrent path overlay
  under the prefix not matched by the sweep's own moved/vanished diff, after
  PR #711's digest-mismatch and unseen-`FeedAbsorb` retry checks) — when both
  observed the identical leaf set and digests under the prefix, no phantom or
  stale byte is possible and the sweep commits `Trusted`. Additionally, while a
  published memo already carries unabsorbed event losses
  (`pending_losses() > 0`) with no open feed doubt, `currency_pass_until`,
  `door_observation`, and `door_observation_probe` skip redundant
  `cookie_barrier` / `cookie_probe` unwatched-directory looks that can never
  vouch an `Untrusted` memo (re-running a real cookie barrier before vouching
  if a concurrent sweep restores `Trusted` in between), breaking the
  overlapping-look sweep cascade. Prefix notes track their own sequence separate
  from path overlays (recording `evicted_prefix_seq` before incrementing
  `prefix_seq` for the newly inserted entry on cap eviction), so a
  scope-changing sweep (`scope_seen != out.scope`) with no concurrent path or
  membership mutations never retries into `WouldBlock` on quiet or empty
  unwatched looks: it commits the new scope whole on attempt 1, staying
  `Trusted` when no noted prefix overlaps or follows `out.started_order` and
  noting a fresh event loss (`scope-change-sweep-concurrent-prefix`) whenever
  any noted prefix does (or prefix tracking evicted), so one same-scope warm
  sweep settles any newly admitted files.
- **Out-of-scope leaf overlays during a scope-changing sweep.** When
  `set_overlay_leaf` or `remove_overlay_leaf` refuses a path outside the
  memo's current `old_scope` while any unlocked sweep is active, it increments
  a dedicated monotonic `out_of_scope_seq` counter rather than leaving no
  trace or crowding `recent_overlays.paths`. Same-scope sweeps ignore
  `out_of_scope_seq` completely (zero churn on ignored files), while a
  scope-changing sweep (`scope_seen != out.scope`) whose `out_of_scope_seq`
  advanced still commits the new scope whole on attempt 1 (no `Retry` /
  `WouldBlock` livelock) and notes a fresh event loss
  (`scope-change-sweep-concurrent-out-of-scope`) so one same-scope warm sweep
  absorbs newly admitted creates and removes before any caller vouches the
  tree as `Trusted`.
- **Unlocked feed apply against a floor sweep.** `begin_unlocked_apply`
  records the memo's `next_sweep_start_seq` before releasing
  `Mutex<DomainCache>`. When `commit_paths_apply` finishes through
  `finish_unlocked_paths_apply` and `self.next_sweep_start_seq` has advanced
  (a newer unlocked floor sweep started after this apply's off-lock reads
  opened, `A_start < S_start`), `finish_unlocked_paths_apply` returns
  `Invalidated` so the apply retries its disk reads strictly after the newer
  sweep started (without calling `note_concurrent_membership()` in
  `verify_commit_config` on an invalidated echo attempt, which would bounce
  the in-flight sweep into a retry loop). For the opposite order
  (`S_start < A_start`, where a floor sweep started before a feed apply or
  echo), `recent_overlays.paths` records independent sequence stamps per kind
  (`write_door_seq` for governed write-door overlays written under
  `.meridian/write.lock`, `feed_absorb_seq` for feed absorbs, and
  `feed_echo_seq` for same-digest feed echoes, together with pre-read
  `ObservationOrder` stamps on `FeedAbsorb` and `FeedEcho`) so a pre-sweep
  `WriteDoor` or `FeedAbsorb` retained across overlapping sweeps never bleeds
  onto a post-sweep `FeedEcho`. `RecentOverlays::prefixes` stores each
  `PrefixOverlay` window independently per prefix (never convex-hull merged
  across disjoint observations, capped across all windows at
  `RECENT_OVERLAY_CAP`), recording `(start_mut_seq, at_mut_seq]` for the
  mutations performed by that prefix apply (or an empty span `(m, m]` for
  mutation-free prefix observations so no earlier standalone absorb is
  retroactively covered), and `RootSweepOutput` stamps `finished_order` after
  all off-lock disk reads complete: a prefix suppresses a sweep if any relevant
  window has `finished_order < started_at` (§6.4 prefix-removal ladder), while
  any relevant window overlapping `[started_order, finished_order]` records
  `OverlappedLook` without demoting a strictly post-sweep suppression.
  `try_commit_root_sweep_deferred` keeps post-sweep `WriteDoor` overlays and
  strictly post-sweep (`finished_order < started_at`) `FeedAbsorb`/`FeedEcho`
  overlays without retry, checks every overlapped non-`WriteDoor` `FeedAbsorb`
  and `FeedEcho` not produced within a strictly post-sweep suppressed prefix's
  `(start_mut_seq, at_mut_seq]` span (evaluated independently) and returns
  `SweepCommit::Retry` on any digest disagreement in `moved`/`vanished` or any
  uncovered unseen/ABA `FeedAbsorb`, and on any non-`None` `SweepPrefixLoss`
  clears `served` and `served_mirror` and holds `committed_sweep_*`. To bound
  retries under steady external writes without blocking `Mutex<DomainCache>`,
  arriving floor waiters skip `ApplyMode::Full` while a sweep is in flight and
  vouch cannot succeed, and retrying unlocked sweeps (`attempt >= 1`, in both
  `run_unlocked_floor_sweep_until` and `door_floor_sweep`) hold a
  `DeferFeedAbsorbGuard` that defers concurrent unlocked `FeedAbsorb` commits
  (leaving their paths, prefixes, and unwatched looks queued in the feed) so
  convergence is bounded to at most two sweeps. `DomainCache::served_fold`
  never populates `served` or `served_mirror` while the memo lacks a verified
  loss-free observation (`scope_seen.is_none() || restored_unobserved ||
  pending_losses() > 0`), so subsequent `overlay_root()` calls cannot republish
  an unverified root into fast-path named reads until a clean observation
  restores it.
- **Rebaseline concurrent overlays.** When `commit_rebaseline` hits
  `ConcurrentPaths` and preserves a concurrent overlay onto `fresh` for
  re-queued verification, it notes `rebaseline-preserved-concurrent-overlay` so
  `GuardCurrency` stays `Untrusted` until reconciled, and
  `adopt_from_rebaseline` clears `served` and `served_mirror` (`None`) instead
  of publishing the unverified patched root.
- **Take-and-apply lock grain.** Taking the feed's pending set and committing
  its result into the resident memo stay atomic to every §6.7 voucher through
  a per-feed apply gate (`WorkspaceFeed::apply_gate`), never by holding
  `Mutex<DomainCache>` across disk I/O. Lock order is strictly
  `(optional write flock) -> apply_gate -> Mutex<DomainCache> -> feed.state`,
  and write-door callers bound both waits under one door budget. Between
  prepare and commit, `Mutex<DomainCache>` stays free across member reads,
  `lstat`s, leaf hashing, domain-config echo checks, and `Rung::Rebaseline`'s
  `fresh.root` rebuild; any write door that lands concurrently updates the
  memo without blocking on the apply gate. Before dropping `Mutex<DomainCache>`,
  prepare arms the memo's concurrent-overlay tracker (`active_sweeps` /
  `recent_overlay_paths`) and records the memo's identity, sequence numbers,
  and cross-thread `ObservationOrder`;
  commit skips any path concurrently overlaid by a write door (preserving the
  newer overlay and re-queuing the path for verification on the next pass, on
  both `Pending::Paths` and `Rung::Rebaseline`); on `Pending::Paths`, commit
  also intersects `ConcurrentPaths` against `original_prefixes` so any newly
  born leaf overlaid under a removed prefix is added to `requeue_dirty`, and
  whenever `requeue_dirty` is non-empty it skips
  `note_concurrent_prefix_window`, carries `original_prefixes` back as
  `requeue_prefixes` (noting a `"requeue-removed-prefix"` loss whenever a floor
  sweep is in flight so that sweep cannot commit a deleted unseen file as
  `Trusted`), and returns `Applied::Requeued` (`collapses_doubt() == true`).
  Inside `apply_paths_unlocked_inner`, a transient `Applied::Requeued` retries
  the skipped `requeue_dirty` and `requeue_prefixes` under the same
  `apply_gate` hold up to `MAX_UNLOCKED_APPLY_ATTEMPTS` whenever sufficient
  caller budget remains (sparing a full-corpus floor sweep on routine one-file
  overlap without dropping an already-held memo near deadline expiry); only if
  retries exhaust or the remaining budget is below the retry floor does it
  re-queue both `requeue_dirty` and `requeue_prefixes` into the feed, restore
  any drained unwatched looks, and return `Applied::Requeued` so no caller
  (`currency_refresh`, `door_observation*`, `vouched_quiet*`, `lock_current`,
  or quiesced `NonCollapsing` borrow) can vouch the stale overlay root as
  current or admit a guarded write on a stale `if_root`. Commit also retries on
  a concurrent floor sweep or membership change; when a bounded caller has less
  than `UNLOCKED_APPLY_RETRY_MIN_BUDGET` remaining on `CommitPathsOutcome::Retry`
  before retry exhaustion, it defers without collapsing to `MissedEvent`
  (re-queueing `paths` and `kept_prefixes`, noting `"requeue-removed-prefix"`
  only when `kept_prefixes` is non-empty with a sweep in flight, restoring
  unwatched looks, and returning `Applied::Requeued` with the held memo), and
  rolls any uncommitted taken pending set back into the feed before releasing
  the apply gate if a bounded commit lock expires.
  On `Rung::Rebaseline`, `adopt_from_rebaseline` transfers the overlay journal
  and the shared `served_mirror` handle onto the replacement memo (immediately
  publishing the replacement's folded root so lock-free `mirrored_head` and
  named-read fast paths stay current), and bounds `committed_sweep_order` by
  the rebaseline's `ObservationOrder` (clearing it whenever concurrent
  write-door overlays were preserved and re-queued). An unlocked floor sweep
  committing across an `instance_id` change yields only when the replacement
  memo's `committed_sweep_order` is strictly later than the sweep's
  `started_order` and its `acked_losses >= out.losses_at_start`; otherwise the
  sweep returns `Retry` so an older off-lock rebaseline can never discard a
  newer floor sweep's reads or `losses_at_start`.
- **Idle re-check — suspicious-only, no timer.** Re-checks run only on a named
  doubt — a cause in the ladder above, a failed spot check (vouch failure), a
  cookie timeout, an outside edit of the domain config (§6.7) — and may ride a guard-path touch. Zero background
  work when healthy (requirement 6, "no waste anywhere"). The periodic idle
  sweep is declined at a price: silent event-stream loss with no named trigger
  waits for a guard.

#### Document residency and retained member versions

The unit of residency is a member version, identified by workspace, relative
path and content leaf digest. Each served generation retains membership,
length, digest, UTF-8 service condition, name/alias rows, the mount names
its wikilink and embed targets address, whether it carries a lock row (a pin
or a refused `meridian-lock`) and the mount names its lock addresses name,
independently of whether its document is hot. Each of these is fixed when the
member version is parsed; a question they answer never pins a body. The memo, feed, ring and these descriptors stay
resident for a subscribed root. A cold member is still a member: eviction
cannot change a fingerprint, name resolution, a scan's coverage, or a node rev.

`MRD_RESIDENCY_HOST_BYTES` is the residency host's budget: a process-wide
budget in allocated bytes of registry-managed corpus and subscription state,
shared across roots. A positive value installs one host, one controller
with that limit and one raw store, and every engine generation and watcher
baseline is built through it; the budget sweep then runs on the floor and
does not read `MRD_MAX_RESIDENT_BYTES`. Unset installs the same host with B
set to min(physical memory, 16 GiB) (`sysconf(_SC_PHYS_PAGES)` pages), so a
daemon nobody configured still bounds its cached bodies by the default body
cap: the eager engine keeps every parsed tree and body of every member
resident, 6.1 GiB live on a 384,000-page sessions root, where a 32 GiB
host's floor read 0.96 GiB. The 16 GiB ceiling is there because the body cap
and the SQL pool below are fractions of B and both fill: a host whose B was
its 185 GiB of physical memory (a 4 GiB body cap and a 2 GiB pool) held
7.9 GiB of anonymous memory with 2.8 GiB of bodies, 78 minutes after its
start. At 16 GiB they are 1 GiB and 1 GiB. The floor sweep then runs
against 16 GiB, and `MRD_MAX_RESIDENT_BYTES` bounds nothing; an operator who
wants another bound sets B. `0`, or an
unset value where physical memory cannot be read, installs no host: the
daemon keeps the eager engine, and `MRD_MAX_RESIDENT_BYTES` keeps its own
meaning there, the estimated budget of whole-workspace eviction. A value
that is not a whole number of bytes refuses at start.

A residency host also carries a separate cap on reclaimable cached bodies
(unpinned parsed bodies plus their sole-owned raw buffers), configured by
`MRD_RESIDENCY_BODY_CAP_BYTES`. Unset, the host defaults the cap to
`min(B, clamp(B / 16, 256 MiB, 4 GiB))` — 512 MiB on an 8 GiB host, 1 GiB on a
16 GiB host, 2 GiB on a 32 GiB host, and 4 GiB on a 64 GiB host. `0` disables
the separate cap (bodies are then bounded only by `B`), and any value that is
not a whole number of bytes refuses at start. Whenever reclaimable cached
bodies exceed `body_cap`, the controller sheds unpinned bodies in LRU order
(scans before reads) until reclaimable bytes are at or below the cap. Active
operation pins, load-peak admission, and the reaper's floor eviction sweep stay
governed by `B`, so a body larger than `body_cap` still loads and serves while
pinned and sheds when its last pin drops.

The accounting separates three owners: the non-sheddable
substrate above; pinned bodies being used by operations; and reclaimable raw
bodies/parse trees. Charge shared allocations once, including a body shared
between the query corpus and watcher. Count string/vector capacities, recursively owned node data,
slot/index storage, retained frames and watcher bodies; a raw-byte multiplier
is not the unit. The counting-allocator probe
`crates/registry/examples/residency_breakdown.rs` calibrates the accounting
against actual allocation/deallocation, with RSS+swap alongside it.
Allocator bookkeeping, retained free pages, thread stacks, compiled run
modules and native SQL allocations are separate process costs, so fitting
this budget alone cannot prove a process RSS limit.

SQL keeps its own memory policy, with a host or without one. Each
workspace's SQL cache is its own `DuckDB` instance with its own buffer pool.
Under `DuckDB`'s default `memory_limit`, 80% of RAM, that pool keeps every
block a query has read until it holds the whole store: on a 112,800-page
sessions root it held 1.80 GiB of a 1.93 GiB store on a 55 GiB host and
1.68 GiB of 1.75 GiB on a 47 GiB one. B is the host's budget (`MRD_RESIDENCY_HOST_BYTES`, independent of
`MRD_RESIDENCY_BODY_CAP_BYTES` and the default body cap), or without a
host the machine's physical memory (`sysconf(_SC_PHYS_PAGES)` pages; where
that cannot be read, each cache keeps `DuckDB`'s default `memory_limit`,
runs the thread count T below without an L, and nothing else below
applies). Each cache runs under a steady `memory_limit` L of B/16, held
between 512 MiB and 2 GiB: 512 MiB on a 6 or 8 GiB host, 768 MiB on a 12 GiB
host, 1 GiB on a 16 GiB host, and 2 GiB on a 32 GiB or larger host. L is set when the cache opens and before its restore baseline is taken, so a
caller's own `SET` lasts only that call; and the registry keeps at most
max(1, ⌊(B/4) / L⌋) caches open: every `sql` call, whether its cache
is open already or not, first closes the least recently used caches that no
query holds until the count leaves room for the one it serves, and keeps
their files, which a later query reattaches. This close never takes a cache
a query holds, so it never gives one file two instances; while every open
cache is in use a new one opens past the count, and the next `sql` call
after they are released closes back down to it. The pools' steady limits
therefore sum to at most max(L, B/4) plus the caches queries hold beyond
the count; an append's escalation (below) adds only what it reserved on the
controller. Unregistering a workspace, the idle reap and an eviction drop the
registry's handle whether or not a query holds it: a query still running
keeps its instance, and the next `sql` call on that workspace attaches the
file a second time while it runs. A read is itself a hold on its cache: it
keeps the shared handle until it ends, so the close above passes over a
cache whose query is still running wherever the call that opened the read
stands. The steady pool is not on the controller's ledger: a query's peak
falls between censuses, and shedding `DuckDB`'s cache through the floor
would evict a whole workspace where the limit lets `DuckDB` drop the same
pages itself.

L is shared by every thread a statement runs on, so each cache also runs
under a steady thread count T = min(P, max(1, ⌊L / M⌋)), where P is
the process's available parallelism (`std::thread::available_parallelism`:
its CPU affinity and cgroup quota, not the machine's core count) and
M = max(128 MiB, 2 × next_pow2(max_body_rg_bytes)) accounts for both baseline
per-thread working memory (`SQL_THREAD_MEMORY = 128 MiB`) and `DuckDB` 2.0's
ZSTD string row-group decompression buffer (a 2,048-row `hist.body_text` group
allocates `next_pow2(rg_bytes)` per scanning thread, reaching 256–512 MiB on
bloated caches, while clean caches with groups ≤ 64 MiB stay at
128 MiB/thread); without an L, T is P. Each append commit (and fresh schema init,
v17→v18 migration, and first checkpoint of an uncached v18 file) persists the
running `(gen, max_rg_bytes, tail_rows, tail_rg_bytes)` geometry in the
single-row `hist.body_text_rg` table inside the same transaction as `hist.pin`.
On open, `open_limited` reads that row in O(1) when its `gen` matches
`hist.pin.gen`; only when the table or matching row is absent (a pre-existing
v18 file opened for the first time, or a v17 upgrade) does it fall back to
measuring `max_body_rg_bytes` after pin and schema validation from
`pragma_storage_info('hist.body_text')`
cumulative physical row-group row counts (`start` is row-group-relative) joined
by range to `hist.body_text.rowid` and `hist.body` spans without decompressing
`text` (corrupt or missing-schema cache tables recreate empty; v17 caches
upgrade atomically in place to v18 by backfilling `hist.doc_superseded` /
`hist.base_superseded`, replacing views, persisting `hist.body_text_rg`, and
stamping a zero-delta `gen + 1`
v18 pin row, falling back to recreate on corruption or memory-limit refusal;
fresh v18 files stamp an atomic `gen = 0` schema sentinel in `hist.pin` so
pre-v18 binaries safely recreate on downgrade; memory refusals and transient
IO/unknown probe errors during row-group measurement keep the file intact and
clamp conservatively to T = 1 gated), set with L before the restore baseline, and
updated on append commit across both aligned and transaction-local row-group
boundaries so misaligned bulk appends after a partial tail do not
under-estimate; tightening patches only `threads` and `worker_threads` in the
restore baseline so concurrent caller `SET`s never leak into it. In the
registry, `SqlStore::open_limited` runs outside the global `sql_stores` map
mutex via a per-workspace open singleflight so opening one workspace's
`sql.duckdb` never blocks `sql` calls on other workspaces while concurrent
callers on the same workspace coalesce into one open and handover close treats
an in-flight open as in-use. Because
`DuckDB`'s `threads` bounds the worker pool while each concurrent executing
statement also scans on its own client thread, a cache with a finite L and
oversized row groups (`max_body_rg_bytes > 32 MiB`, where
`2 × next_pow2(max_body_rg_bytes) > 64 MiB`) serializes execution of
**body-text-reading statements** to one active body read at a time in FIFO
arrival order (snapshots still pin under the store mutex, and queued reads
honor retirement, `caller_left`, and swap/handover drain). Whether a statement
reads `hist.body_text` is decided from `DuckDB`'s own `EXPLAIN (FORMAT JSON)`
plan (expanding `main.body`, user views, CTEs, macros, and `query`/`query_table`
table functions — never by matching query text to bypass the gate), using a
narrow prefilter that only plans single statements beginning (after leading
whitespace/comments) with `SELECT`, `WITH`, `FROM`, or `VALUES`, containing no
internal `;`, and containing no `PIVOT` (whose binder executes during
`EXPLAIN`); everything else (`SET`, `RESET`, `PRAGMA`, `CALL`, `CHECKPOINT`,
`DESCRIBE`, `EXPLAIN`, DDL, multi-statement calls, syntax errors, empty `[]`
plans, or unreadable plans) fails closed (gated) without planning. The scratch
planning connection is registered with the instance policy and watched so
`retire()`, `caller_left`, and drain interrupt slow planning. Metadata-only statements whose plan does
not scan `hist.body_text` (`doc`, `frontmatter`, `record`, `section`, `link`,
`tag`, `task`, etc.) bypass the concurrency-1 cap and run concurrently without
waiting behind an in-flight `body_text` scan, while `ReadDrainGuard`
(compaction swap, close, or handover drain) still turns away every arriving
read — both body-text and metadata — immediately with `workspace_busy` so drain
waits only for reads already executing rather than a queue or stream of new
arrivals. Clean caches remain unserialized. Keeping concurrent `hist.body_text`
execution at 1 preserves full intra-query parallelism T = floor(L / M) within
L/2 decompression headroom (allowing C > 1 concurrent `body_text` scans
alongside T would let T − 1 + C threads decompress toward L) without holding up
metadata queries behind multi-second body scans. Whenever
L ≥ M, simultaneous decompression therefore stays at or below L/2 and a bloated
cache runs slower rather than OOMing; when M > L, T clamps at 1, the engine
logs a warning naming the cache and headroom deficit, and history compaction is
required to avoid OOM. A caller's own
`SET threads` still lasts only that call; an escalation raises L and leaves T. `DuckDB`'s own default is the machine's
core count whatever the process may run on, and a statement's working
memory grows with its threads (below), so under the 256 MiB floor the
default starved each thread instead of bounding the pool: on a 47 GiB,
24-core host whose engine was pinned to 4 CPUs, a 175,000-page sessions
root's task snapshot (a `record` join over 4.8 M `hist.frontmatter` rows)
was refused at 24 threads under 256, 320 and 384 MiB alike, in every run,
and at 8 threads under 256 MiB; at 64 MiB per thread (4 under 256 MiB, and,
set by hand on the same 4 CPUs, 8 under 512 MiB and 16 under 1 GiB) it
and a full `body` scan answered in every run, in 1.1 to 2.1 s. Under
concurrent load on a 16 GiB desk (L = 512 MiB, `MALLOC_ARENA_MAX = 4`,
2.83 M `hist.frontmatter` rows across 1,383 row groups), 8 threads
(64 MiB/thread) exceeded the 4 glibc arenas and spilled under four
concurrent queries (5.7–8.1 s wall), whereas 128 MiB/thread (T = 4 under
512 MiB, T = 2 under 256 MiB, T = 8 under 1 GiB, T = 16 under 2 GiB)
matched the 4 glibc arenas, cut 4-concurrent wall time to 2.1–4.4 s,
trimmed contended 1,200-doc sync stretch from 1.41× to 1.37× (0.239 s to
0.226 s median) and 4-/8-concurrent frontmatter self-anti-join bursts by
15–19%, and cut daemon `VmHWM` from 861.3 to 647.8 MiB (-24.8%) and
post-contended `VmRSS` from 419.2 to 205.7 MiB (-50.9%) without changing
`ROW_GROUP_SIZE`. Sizing L at B/16 (clamped to 512 MiB–2 GiB) pairs with
128 MiB/thread so that every host up to 32 GiB retains at least the same
thread count it had at 64 MiB/thread under B/32 (T = 4 at 6–8 GiB under
512 MiB, T = 6 at 12 GiB under 768 MiB, T = 8 at 16 GiB under 1 GiB,
T = 16 at 32+ GiB under the 2 GiB ceiling) while keeping 128 MiB per thread
and preserving the steady open-cache pool sum of at most max(L, B/4).

L is a steady limit, not a bound on what an append needs. The append that
brings a cache to the generation a call answers from runs before the
caller's statement, and it reads the whole store: the manifest over every
`doc`, the link union over every link, frontmatter-link and lock row, the
aliases over all frontmatter and the base links, each latest view resolving
current rows against `hist.doc_superseded` / `hist.base_superseded` via
`ANTI JOIN`. Separately, `main.record` pre-aggregates `main.frontmatter`
filtered to `key IN ('type', 'status', 'owner', 'session')` before joining to
`main.doc`, and gen-1 cold builds (including background compaction rebuilds)
run a post-commit best-effort `(key, path, ord)` clustering of
`hist.frontmatter` so `DuckDB` row-group zonemaps prune key-filtered queries.
Its appended rows stay in the same pool until
`DuckDB` checkpoints them. What one append holds at once therefore grows
with the store and with `DuckDB`'s thread count, and not with the delta it
carries; by the latest views' definition rather than by measurement, it
also grows with the history since the file was last rebuilt (`hist` is
append-only). On an 82,292-page sessions root under a 6-minute replay soak at 4
threads, incremental appends peaked at 232 MiB (median) and 312 MiB (max)
outside cached table pages with the limit raised, and at 359 MiB under
`DuckDB`'s default limit: hash tables 183–223 MiB and uncheckpointed rows 90–115 MiB at the
peak. A cold build of that root peaks at about 310 MiB, mostly
uncheckpointed rows, and spills rather than fails. A 9,212-page root peaks
at 154–179 MiB. No single statement of the append needs that much alone:
the largest, the link union, completes under 91 MiB at 4 threads and
135 MiB at 30, and single statements need 1.2 to 2 times more at 30 threads
than at 4. Under L, 4 of 144 `sql` calls on the 82k root in that soak were
refused in their append, though no other query ran on the store.

So an append L refuses escalates, and the caller never sees that refusal.
The registry reserves the difference between a raised limit and L through
the controller (`Controller::reserve`, which sheds bodies to make room),
raises that instance's `memory_limit` to it, and runs the append again: 2L,
then 4L, and so on, never past B/2 (a step that would pass it is cut to
B/2; when B/2 is not above L there is no step). Without a host there is no
controller, and a step raises the limit with no reservation. The limit an
escalated append succeeds under is the instance's **rung**: its next append
starts there, the excess over L reserved as a step's is, rather than paying
the refused attempts below it again (an append's need grows with the store,
so a store that outgrew L once outgrows it on every append; on a 5.8 GB
sessions root under a 256 MiB L every append ran three times). A reservation
the controller refuses starts that append at L as before; an append that
fits L again forgets the rung; a reopen of the file forgets it too. The rung
start is no step: nothing was refused, and the counters below do not count
it. The raise also moves what a
read ending meanwhile restores, so a concurrent read cannot put L back
under the running append. Each step ends, on success, refusal, error or
unwind, by putting the instance's open-time configuration back and only
then releasing its reservation. When `DuckDB` cannot lower the limit
because running reads still hold the memory, the instance is retired and
keeps the reservation until the next `sql` call on that workspace reopens
the file under L once its last read has ended, or until the registry closes
the cache; the call that escalated answers `workspace_busy`, and its retry
reads the appended store. The redo is sound because a refused
append leaves the committed store as it was: the planning reads before the
append's one `BEGIN … COMMIT` only read (except on a fingerprint-version
change, which recreates the file first, so the redo cold-builds), and the
transaction rolls back on any error, so the next attempt plans from the same state and yields the
store one unconstrained append yields. A reservation the controller refuses
answers the retryable `workspace_busy`; an append refused at B/2 answers an
`io_error` whose cause names that limit and L. The append shares the
cache's limit with every query running on that workspace, so an append
refused while a heavy query holds the memory escalates the same way. A page
whose rows outgrow B/2 by themselves (the long-heading shape below
outgrows L past about 128 KiB of page) is refused on every `sql`
call on that workspace until it shrinks or leaves: a caller's `SET` cannot
raise the limit for an append that runs before its statement. A caller's
own statement keeps L: its steady `memory_limit` is never raised globally, and
a statement that still fails after retry answers in `DuckDB`'s own words. When
a caller statement fails with a `DuckDB` memory-limit refusal
(`is_memory_limit_message`), however, concurrent statements sharing the same
`DatabaseInstance` pool can push a statement that fits `L` alone past `L` (for
example, multiple non-body metadata queries running side by side outside the
bloated-cache `hist.body_text` permit). Before returning that OOM error to the
caller, the lane rolls back the failed attempt, releases its read permit,
restores global configuration, acquires an exclusive solo permit on `ReadGate`
(waiting in FIFO order for every active read to finish while holding new
arrivals, and still honoring retirement, `caller_left`, and `ReadDrainGuard` so
compaction swap and handover drain never wait behind queued retries), re-opens
and re-pins the snapshot transaction, and runs the statement **once alone**. If
that solo retry succeeds, the caller receives the rows (with the re-pinned
generation's `as_of_fingerprint` and `sampled_utc_ms`) and the engine logs the
absorbed OOM retry; if it fails again — or if any SQL statement fails for any
reason — the engine logs a single diagnostic line naming the cache file,
`query_hash`, `peer_pid`, error kind, active concurrency, `memory_limit`,
whether an OOM retry ran, and the truncated error text (`docs/run-plane.md`
§ The failed-SQL line).
A `SET memory_limit` before it in the same call lifts L for that call only;
a face that takes one statement per call has no such lift, so L itself has
to serve the statements callers run. L grows with B because the stores
grow with the host: the largest store, a 6,562-page transcripts root with
1.5 GB of body text bound only on a 55 GiB host, has live statements
(a term's hits with their context, ordered by path; a `GROUP BY path HAVING
bool_or(regexp_matches(text, …))` count) that are refused under 256 MiB and
answer at 512 MiB in 1.6 to 3.4 s; under a 58.8 GiB host's 2 GiB ceiling L
each answers, through `mrd sql` and through a one-statement face, and the
two caches' pools fit within the B/4 steady pool. The 512 MiB floor bounds
small hosts (6–8 GiB) while keeping T = 4 at 128 MiB/thread. L also holds
the cache's own uncheckpointed pages after an append, so a statement near L
can be refused on one call and answered on the next.
A statement already running when another call's append escalates shares
the raised limit until that step ends.
`DuckDB` refuses memory in three wordings ("failed to pin block of size",
"could not allocate block of size", "failed to allocate data of size"), and
each of them escalates. `mrd status --residency` reports the escalations,
with a host or without one: how many steps were taken, the largest
reservation (the largest raise past L, without a host), when the last one was taken, and how many
appends were refused for memory after all (`status.md` § The residency line).

History compaction bounds that growth (`wire-contract.md` § A.11, history
compaction), and is on by default at multiple `2` (`MRD_SQL_COMPACTION=0`
disables it, or a whole number `m >= 2` sets the multiple). Its
rebuild is the cold build a deleted cache gets, made in a second instance
beside the serving one, capped so background compaction cannot starve
foreground hooks and queries on a loaded host: `threads` and `async_threads`
are capped at `2`, the steady `memory_limit` is `min(L, clamp(L / 2, 256 MiB,
512 MiB))` (so the steady limits' sum above is passed by at most `min(L, 512
MiB)` while it runs), and append escalation is capped at `min(B / 2, clamp(2 *
L, 1 GiB, 2 GiB))` (with an explicit escalated `CHECKPOINT` before closing the
rebuild file so shutdown checkpoint compression cannot silently fail inside
`Drop`, and a throttled `malloc_trim(0)` after compaction finishes); it holds
no handle on the serving cache, which the close, the idle reap and an eviction
treat as they would any other. The live serving cache keeps its full steady
`L` and `threads` after the swap. Its swap drains the reads of the instance open at that
moment and no older one: a query still running on an instance whose handle was
dropped (above) removes the new file's WAL when it closes, so a crash before
the new instance's next checkpoint loses the appends since that checkpoint. The
pin rides in the same transaction, so the next append re-derives them. On a
144,915-page sessions root whose
`hist.frontmatter` held 10.7 times its 1.08 M live rows, one rebuild took
97 s and 106 CPU-seconds at 16 threads under a 1 GiB L, and raised the RSS
of a daemon whose engine was warm but whose bodies had not been loaded from
0.48 to 4.35 GiB, most of it the bodies leased to project the pages; the
new file was 1.49 GB against 6.74 GB. The same queries over the rebuilt
file ran in 29 to 37 percent of the time they took over the old one (a
task board 0.43 s → 0.16 s, `frontmatter` by key 0.14 s → 0.04 s), and the
querying process peaked at 0.41 GiB against 1.30 GiB.

The `memory_limit` bounds what `DuckDB`'s buffer manager holds, cached
pages and a query's working memory alike (a `count(DISTINCT text)` over the
76,000-page corpus raises the daemon's RSS high-water mark by about 2.0 GiB
under `DuckDB`'s default limit and by about 0.14 GiB under L), and nothing else. Two
process costs of a cache stay outside it and off the ledger. One is the
transient peak of a load: while a page's rows are appended, `DuckDB` holds
the rendered text outside its pool, so the peak grows with the stored rows
whatever the limit. The first query over a 131,075-byte long-heading page
raises the daemon's RSS high-water mark by 802 MiB under the default limit
and by 830 MiB under L. The other is freed memory the allocator keeps: glibc can hold a finished
load's, shed body's, or incremental rebuild's pages on its per-arena free
lists, so RSS after load peaks or workspace edits can stand far above live
memory — especially when `DuckDB` 2.0's default `async_threads` (`4 * nproc`)
spawns dozens of idle threads per open cache and drives glibc to allocate
dozens of 64 MiB arenas. `SqlStore::adopt` bounds `async_threads` alongside
`threads` (`SET async_threads = sql_threads(L)`, or the compaction cap `<= 2`
for background rebuilds), and on glibc Linux the daemon
caps arenas (`mallopt(M_ARENA_MAX, 4)` when `MALLOC_ARENA_MAX` is unset) and
calls `malloc_trim(0)` after workspace drops (`reap`, `evict`, `unregister`),
after history compaction, and on each reaper pass. For immediate reclamation under host memory pressure
without a daemon restart, the registry socket also serves `{"op":"trim"}`
(`Request::Trim` → `Response::Trimmed`): it sheds unpinned cached bodies in the
residency controller, closes idle `SqlStore` handles (active queries keep
theirs), re-censuses the floor, and calls `malloc_trim(0)`.

The allocation census is split at ownership boundaries. `model::allocation`
counts raw buffers (including their shared-owner allocation) separately from
recursively owned tree data; both use capacities, not initialized lengths.
The root `Document` object is inline in its owner's allocation and is charged
there. `SharedBytes::allocation_id` identifies a live raw allocation so hosts
can count a document/watcher alias once. `RawStore::heap_bytes` covers its
required-backing index capacity, weak-held record/segment allocations, live
segment paths and shared directory allocation. It reports Rust heap storage,
separately from `RawStoreStats`'s disk/logical census. A dead weak entry still
owns its control allocation until pruning releases it. The substrate owners
have their own censuses: the name index (`CorpusIndex::heap_bytes`), a
generation's slot map, slot facts and leaf records
(`WorkspaceEngine::heap_bytes`), the workspace memo with its resident tree
(`DomainCache::heap_bytes`), the ring's frames (`RootRing::heap_bytes`) and the
watch state's baseline map (`WatchState::heap_bytes`). The memo's stamp
clock closure is its own allocation (the registry builds one per binding);
what the closure captures is its owner's. Owners share `Arc` allocations
across generations, so these censuses take one `residency::census::Seen` and
count each shared allocation once (or, for `GenerationMap` trees inside the
host floor census, cache each immutable page's isolated subtree byte total on
the page, tag each cold-built map with a lineage id inherited only on clone so
disjoint cold rebuilds short-circuit directly to the cached isolated total in
O(1), skip `prior` key lookups whenever a map's value sizer returns `0`, and
diff same-lineage live generations of the same workspace against earlier ones
by skipping shared `Arc` subtrees via `contains_page` and shared value `Arc`s
at the same key up to a per-census detached-leaf budget before falling back
only on additional detached leaves (never shared branch subtrees) to cached
`subtree_bytes` as a conservative upper bound that never under-charges,
producing the exact same total in O(1) when unchanged and O(|touched| log N)
after an incremental publish while keeping cold rebuilds and bulk edits bounded;
`Watcher` likewise maintains its baseline entries' byte sum incrementally across
`replace` and `advance` so `Watcher::heap_bytes` is O(1)). `Seen` keys an
allocation by address and
holds a clone of every `Arc` it counts until the census ends, so a census
that walks owners one at a time — upgrade, count, drop — cannot meet a freed
allocation's address reused by a new one and skip it. std does not expose a
`BTreeMap`'s node allocations; those are charged at an upper bound (every
non-root node holds at least five entries, each charged at the internal-node
size; an empty map one node, since a map emptied by removal keeps its root),
so a census may exceed its owner's heap and never falls below it.
`crates/registry/tests/floor_census.rs` checks each census against the bytes
its owner's drop frees, at a few hundred members and on tiny owners whose
bound slack is smaller than any one term. These censuses are
quiescent ownership measurements, not synchronization with concurrent callers;
their temporary census work is outside what they report.

**The host floor.** A residency host (`registry::residency::Host`) charges
one controller floor, set from one census of everything its registry reaches
(`Registry::floor_census`), each shared allocation counted once: every
generation in the engine map and every older generation an operation still
holds (recorded as a weak handle at publish, pruned at census), each with its
`Arc` allocation; each workspace memo, and each ring in the rings map with its
watch state, each with its `Arc`; and `RawStore::heap_bytes`. The census runs
after a generation is published, after an eviction that removed state (idle
reap, budget sweep, `unregister`), and at each reaper tick
(`Registry::charge_floor`). Memo and ring growth, and a subscription's
priming of a ring with its watch state and store records, reach the floor at
the first census point that finds the owner free, at the latest a reaper
tick that does; a tick runs `reap_interval` after the previous sweep
finished. A census takes a ticket before it measures and sets the floor only
if no later ticket has, so an older overlapping census never overwrites a
newer total. It takes owner handles out of the registry maps under their
locks. It holds the generations only while it measures them, and releases
them before it visits each memo and ring, one at a time and without waiting:
a memo or ring whose lock is busy is charged what its last measurement found
(nothing, for one never measured). The host keeps that per workspace under
the ticket that recorded it and forgets a workspace no census lists; a census
with an older ticket neither overwrites nor forgets what a newer one
recorded. So a census never waits behind a floor pass, a reconcile or a
prime, and until a census finds a busy owner free the floor lacks that
owner's growth since its last measurement. A store census that
fails leaves the floor where it was. A host serves one registry. Not in this
floor: the registry maps' own tables, the host's last-measurement table, a
feed's dirty set, SQL handles, compiled run modules, and a ring or a memo
that outlives its map entry. A subscribed ring never leaves the map; the
holders that outlive an eviction are requests that took the ring's or the
memo's handle before it (a run submission for its whole life, a script, a
delta sink, a write door), each keeping up to a whole ring until it returns —
its watch state, about 28 MB at 76k members, and up to 256 frames — or the
workspace's memo, and the memo's stamp closure, which keeps the ring until
the same sweep unbinds it.

**The reaper under a host.** Bodies above the floor are the controller's to
shed; the floor is not. The budget sweep (`Registry::reap_to_budget`) of a
registry with a host trims the controller, re-censuses the floor, and then,
while the floor alone exceeds the controller's limit (`floor_overage`),
evicts one whole workspace and re-censuses: the least recently used warm
workspace with no live sub cursor, saved first and decided under the same
critical section as the eviction without a host, so a sub claim landing in
the window keeps its workspace. The eviction is the same total eviction
(engine, ring, feed, memo, SQL handle, compiled modules). When no candidate
is left and the floor is still over, the sweep logs the floor and the unmet
amount and returns. It never evicts for overage above the floor (bodies,
pins, reservations). A sweep evicts only when the sweep before it also found
the floor over the limit: the registry keeps each sweep's verdict — whether
its census, or its last eviction's, left the floor over the limit — and a
sweep that finds the floor over after one that did not evicts nothing. So an
overage shorter than one reaper period (a generation an operation holds past
its publish, an owner a census found busy) costs no workspace, and a lasting
one is met one period later. That period has a price. While the floor alone
is over the limit, the controller's `trim` sheds every idle body and every
member load is oversized (its bytes exceed `limit − floor`), so loads are
served one at a time through the serialized slot; the rule keeps that state
up to one more reaper period before an eviction relieves it — from onset to
eviction about 2 × `reap_interval` (60 s, counted in 200 ms sleeps, sweep and
idle-reap work excluded) against about 1 × without the rule — and nothing
bounds the floor's growth in that window, as before, for twice as long. An
overage seen at every other sweep is never evicted. A daemon's first sweep
after it starts never evicts (the kept verdict starts clear). Activating a
host weighs this trade. An eviction releases the registry's references
only: a generation an operation still holds stays in the floor until
released, so a sweep that follows one over the limit can evict every
unsubscribed workspace while a long operation holds a large generation. The
sweep's censuses run alone. A census holds
every live generation while it measures them, so one overlapping an
eviction's census would have that census charge the evicted generation again
and the sweep evict a second workspace for an overage one eviction met. The
host therefore gates the generation phase: an ordinary census holds the gate
shared, the sweep's censuses hold it exclusively and take their ticket inside
it, so the sweep waits for the censuses in flight to release their
generations — their measuring time, never a memo or ring lock. With a host
the sweep's raw-byte budget argument is not used; the controller's limit is
the budget.

`registry::residency::controller` owns the shared admission ledger and member
LRU. Handles with the same retained byte identity share one slot across roots
and generations. Admission publishes that identity's shared reservation before
the local loader starts; calls arriving in that interval join the same charge.
Admission rechecks the row after each unlocked interval. If another call has
already made it hot or started a call, admission returns to selection without
minting a new wave. A call settles only its own retained reservation, and the
last reservation reference unpublishes its wave even while hot hits continue.
Local flight selection is prepared under the ledger and slot locks; resolving
that prepared action does the I/O or waiting only after both locks are released.
A dropped unstarted action settles or unregisters its local flight before its
reservation ends. This is not preemptive cancellation of an already blocked
source read. At successful publication, measured body bytes replace that part
of the declared reservation; the remaining reservation covers flight cleanup.
Its managed pins protect bodies, and its raw leases preserve
charges when bytes outlive a parsed body or descriptor. Callers must keep a
managed lease for any raw owner they retain; an untracked clone of a document's
public raw Arc is not an accounting lease. Cloned trees and output buffers
belong to explicitly charged staging or metadata owners. Non-body owners declare measured
floor charges, held until their allocation is destroyed, and load callers
declare a conservative peak reservation before I/O. The floor charges are
measurements, not a raw-length multiplier or an RSS estimate; the peak
reservation is the length rule below. The controller
counts its own tables, descriptors (each member's version descriptor and the
source handle allocation it alone owns) and reservation metadata separately.
An admission turn reserves the table rows its wave would insert before it
measures the fit, so the fit counts them, and gives that capacity back before
the ledger unlocks when the turn opens no wave: a load that is refused, or
that first sheds a cached body, leaves the floor where it stood.

**Load-peak declarations.** Every load of a version is admitted under one
rule of its byte length, `residency::load_peak(len) = 72 KiB + 416·len`: the
catalog's serving slots and the watcher-baseline provider
(`residency::retention::Retention`) both declare it from the member's byte
identity, so a host carries no peak of its own. The fixed part covers the raw
store's 64 KiB copy buffer and the load's bookkeeping, measured at 66.8 KB on
every load. The per-byte part covers the source bytes, the retained document
tree and the parser's transient staging, which follows the document's shape
and not its length alone: nothing available at admission measures a parse's
peak, and the syntax-node count does not predict it (a list or a table emits
no dialect node and still stages 24 to 48 bytes per raw byte). The rule is
therefore sized to the worst shape observed, with the rest of the set far
under it; it can be a function of length only because no shape grows its tree
or staging faster than its bytes (below). `crates/registry/tests/load_peak.rs`
measures one cold load per shape with a counting allocator. The parser's
tree, the dialect list and the model's children grow by doubling on counts
of constructs, not bytes, and one of them holds `n − 1` entries, so a page of
`n` repeated units peaks highest per byte just past a doubling, at `2^j + 1`
or `2^j + 2` units whatever the unit's length. The probe samples every repeated-unit shape at
exactly those counts, for every `2^j` units within about 64 KiB, and about
4 MiB under `LOAD_PEAK_SWEEP=full`, the run this table comes from (the unit
length is the average of the first 1,024 units, so the shapes whose units
lengthen with their index are sampled past that reach: `tags`, `block-ids`
and `wikilinks` up to 1.23 times past it in the default sweep, and with
`tasks` and `headings` up to 1.47 times past it in the full one); the shapes not
built of repeated units (frontmatter, long headings, wide tables) at `2^k`,
`2^k + 1` and `1.5·2^k` bytes. The default sweep also loads bare headings, a
code-span heading over a bare heading, and three bare headings then a code
span at about 1 MiB, so a peak that grows faster than the length on a path
those three shapes exercise goes red in CI. A superlinear peak on the
block-id path, or in a construct none of the three contains (links, tables,
lists, frontmatter), shows only in the full sweep, which is run by hand. The
probe asserts that each peak is at most its declaration. Per shape, at the
length where it peaks highest, in bytes per raw byte (the whole load above
the 66,776 B fixed part):

| shape | worst length (B) | retained tree | parse alone | whole load | declaration ÷ load |
|---|---|---|---|---|---|
| `prose` | 2,424,718 | 0.0 | 1.5 | 2.5 | 166.10 |
| `bare-tags` | 3,145,731 | 0.0 | 1.5 | 2.5 | 166.17 |
| `tags` | 6,180,358 | 0.0 | 1.5 | 2.5 | 166.28 |
| `cjk` | 3,080,239 | 0.0 | 3.0 | 4.0 | 103.91 |
| `frontmatter` | 1,572,898 | 2.9 | 2.7 | 5.8 | 71.75 |
| `deep-list` | 2,293,764 | 0.0 | 6.0 | 7.0 | 59.38 |
| `rules` | 2,621,445 | 0.0 | 12.0 | 13.0 | 31.99 |
| `code` | 220,101 | 9.8 | 18.3 | 20.7 | 19.87 |
| `list` | 97,218 | 0.0 | 24.1 | 24.4 | 16.59 |
| `inline-html` | 2,359,305 | 0.0 | 24.0 | 25.0 | 16.64 |
| `autolinks` | 3,145,734 | 0.0 | 24.0 | 25.0 | 16.64 |
| `bare-quotes` | 3,145,731 | 0.0 | 24.0 | 25.0 | 16.64 |
| `html-blocks` | 3,670,023 | 0.0 | 24.0 | 25.0 | 16.64 |
| `table` | 4,869,673 | 0.0 | 24.0 | 25.0 | 16.64 |
| `wikilinks` | 284,535 | 10.2 | 25.2 | 26.0 | 15.86 |
| `ref-defs` | 97,206 | 0.0 | 26.1 | 26.5 | 15.35 |
| `block-ids` | 145,254 | 14.7 | 20.6 | 28.8 | 14.24 |
| `headings` | 129,994 | 20.9 | 28.0 | 32.8 | 12.52 |
| `callouts` | 236,487 | 10.7 | 32.5 | 33.2 | 12.43 |
| `footnotes` | 97,218 | 0.0 | 35.1 | 35.4 | 11.55 |
| `tasks` | 129,994 | 16.1 | 39.2 | 39.7 | 10.36 |
| `embeds` | 162,750 | 13.6 | 46.4 | 47.0 | 8.78 |
| `nested-list` | 179,136 | 0.0 | 48.1 | 48.7 | 8.49 |
| `deep-quotes` | 2,359,301 | 0.0 | 48.0 | 49.0 | 8.49 |
| `hard-breaks` | 3,145,731 | 0.0 | 48.0 | 49.0 | 8.49 |
| `one-char-paragraphs` | 3,145,731 | 0.0 | 48.0 | 49.0 | 8.49 |
| `bare-list` | 4,194,306 | 0.0 | 48.0 | 49.0 | 8.49 |
| `inline` | 244,680 | 8.6 | 58.8 | 59.5 | 6.97 |
| `one-row-tables` | 2,359,305 | 28.4 | 56.0 | 59.6 | 6.97 |
| `cell-table` | 2,358 | 0.2 | 88.0 | 61.2 | 5.00 |
| `wide-tables-k64` | 2,334 | 0.5 | 89.2 | 62.1 | 4.93 |
| `bare-fences` | 4,194,312 | 32.0 | 52.0 | 67.0 | 6.21 |
| `long-heading-sections` | 4,194,306 | 44.3 | 42.5 | 68.7 | 6.06 |
| `open-emphasis` | 3,145,731 | 0.0 | 69.3 | 70.3 | 5.91 |
| `inline-links` | 3,145,734 | 0.0 | 74.7 | 75.6 | 5.50 |
| `bare-block-ids` | 3,145,734 | 42.8 | 50.2 | 83.8 | 4.96 |
| `long-heading-code-spans` | 4,194,308 | 18.0 | 83.5 | 84.5 | 4.92 |
| `long-heading-links` | 6,291,457 | 22.7 | 84.6 | 85.6 | 4.86 |
| `bare-tasks` | 3,145,734 | 42.7 | 64.0 | 89.0 | 4.67 |
| `strong-runs` | 2,621,445 | 0.0 | 96.0 | 97.0 | 4.29 |
| `emphasis-runs` | 3,145,731 | 0.0 | 96.0 | 97.0 | 4.29 |
| `ref-links` | 3,670,023 | 0.0 | 96.0 | 97.0 | 4.29 |
| `wide-tables-k362` | 6,292,269 | 0.1 | 96.2 | 97.2 | 4.28 |
| `bare-embeds` | 3,145,734 | 42.8 | 168.2 | 169.1 | 2.46 |
| `code-spans` | 4,194,308 | 64.0 | 176.0 | 177.0 | 2.35 |
| `bare-links` | 2,621,445 | 51.4 | 182.6 | 183.6 | 2.27 |
| `heading-code` | 3,145,740 | 135.2 | 141.8 | 186.0 | 2.24 |
| `headings-then-code-span` | 2,359,305 | 122.7 | 110.2 | 191.2 | 2.18 |
| `heading-code-over-headings` | 4,194,312 | 139.4 | 118.4 | 215.7 | 1.93 |
| `heading-block-ids` | 2,621,450 | 162.2 | 120.6 | 222.8 | 1.87 |
| `bare-headings` | 4,194,308 | 152.0 | 168.0 | 245.0 | 1.70 |

Bare `#` headings are the worst shape found: 245.0 bytes per raw byte at
`2^21 + 2` lines, so the per-byte part, 416, stands 70% above it. Four shapes
follow above 185, all of them headings: one carrying a block id (222.8), a
code-span heading over a bare one (215.7), three bare headings then a code
span (191.2) and code-span headings (186.0). Every other shape in the probe
is at 184 or less; headings with other text, outside the probe, measure up to
160 (`# a ^b`). Headings carrying a block id reach 2,621,450 B in the full sweep and
are not among the default sweep's 1 MiB loads: their model build time grows
with the square of the page.

The whole load is below tree plus parse where the parser's staging is freed
before the tree is complete. Over-declaring costs admission concurrency and
never memory: a 64 KiB prose page reserves 27 MB for the length of its
load, and a page whose declaration exceeds the allowance above the floor
(above about 1.23 MiB at a 512 MiB allowance) loads through the serialized
transient slot, refused while any other load is live. A refused oversized
load becomes the one waiting oversized member for 100 ms, renewed at each of
its attempts, and is answered `Waiting`. While it waits, a new load of any
other member that is not oversized is answered `Paused`; so is one that does
not fit while another member holds the slot, its oversized load running or
its body pinned above the limit. The catalog retries both against the same version every
millisecond. One member waits at a time: while its record is live, an
oversized load of another member takes neither the slot nor the record and
is refused as occupied allowance at once, for its client to ask again. The
waiting member so takes the slot as soon as the live loads drain, whatever
its client does, and a paused load is served once the waiting member has
left the slot or its record has expired. A paused load is owed a turn,
until it is admitted or refused or 100 ms after its last attempt. No waiting
record forms while another member holds the slot or while any load is owed
its turn: an oversized load kept out by either takes no slot, is answered
`Waiting` and is retried the same way. The member whose own record is live
is not kept out by the loads it paused, and that record formed while no
other member held the slot. A paused load therefore waits out one oversized
load, the one in the slot when it was paused or the waiting member whose
record paused it, besides the loads that were live before that member's:
after each oversized load the paused loads are admitted before the next
oversized load or record. A paused load can wait up to 100 ms beyond that
load: a waiting member whose attempt was answered `Busy` because the slot's
shed failed keeps its record live until its client asks again or the record
expires, and fitting loads stay paused meanwhile (two and three members
with 5 and 50 ms loads, each asked again within 1 to 200 ms, held no fitting
load longer than 105 ms and none was refused; with 1,200 ms loads and readers 300 ms apart, every reader was
served, the longest after 1,204 ms). What remains: oversized members are
not ordered among themselves, so one kept out without a record can be passed
by another that asks first when the slot frees (three members with 5 and
50 ms loads: each was served in every 4 s run, none went unserved longer
than 858 ms). Each lease retries until 2 s after its first
`Waiting` or `Paused` answer: after that the waiting member is refused as
occupied allowance, and a paused load is admitted past the pause on the
ordinary terms, so a live load that does not drain holds no other member's
lease longer. The 2 s is each lease's own: a request that takes several cold
leases in turn can wait 2 s at each while a waiting member's client keeps
asking behind a load that does not drain. A join
of a live load and a hot hit are not paused, one member waits at a time,
another member's attempt never renews the record, and an abandoned record
expires. So fitting traffic whose loads end within the 2 s cannot starve an
oversized page, and a fitting load is never refused because another member
waits; past its 2 s it can still meet occupied allowance. Fitting loads that
each outlast the 2 s can overlap without a gap once they are admitted past
their pauses, and then no oversized load is served while they last: with
three readers of 2.5 s loads, neither of two oversized members was served
in 3 of 12 ten-second runs. A shape outside this
set that stages more than 415 bytes per raw byte loads past its declaration;
the ledger observes that only when the retained body exceeds the
declaration, and does not observe transient staging.

**An overrun is learned, never a member fault.** A load whose retained body
(source bytes, tree and body) exceeds the peak it was admitted under is an
overrun. The first caller to see it records the observed retained bytes on
that version's row, counts the overrun (`peak_overruns` in the report,
beside the largest `peak_shortfall`) and logs one line naming the version's
length, its declared and its observed bytes; every caller that shared the
load releases the body, and the row sheds it before any colder cached body,
since shedding it alone restores the limit. One overrun is counted and
logged once, however many callers shared it. A version's parse is
deterministic, so its next load retains the same bytes: every later
admission of that version declares the rule's peak plus the learned bytes,
and the self-blocked question below asks it of that declaration. The
learned bytes bound what such a load retains; its transient staging is
still bounded by the rule's peak alone. The same pin then retries once, at
once, under the learned declaration. No call joins a load admitted under
less than its version now declares: while such a load is live, a call is
answered `Settling` and retried after a pause like any other settling
version, and so is a new load of the version while that load's reservation
is still held after its calls ended (a caller that shared it has not yet
returned), so the retry never meets that reservation at the serialized
slot. The retry's load fits and is served; or it exceeds the allowance
above the floor and takes the serialized transient slot when no other load
is live; or it is refused for occupied allowance while one is. An overrun
is never reported as a fault of the member version. What is learned lives
as long as the version's row, so a version that leaves every generation
learns again.

**The report's door.** The controller's report leaves the process through
the daemon's `residency` admin request, beside `ping` and `list` on the same
socket: `{"op":"residency"}` answers
`{"status":"residency","report":R,"sql_escalations":S,"watchers":W}`. `R`
is `null` for a daemon with no host, else the report's fields as whole
numbers of bytes or counts — `limit`, `body_cap` (`0` when disabled; omitted
by older daemons, read as `0`), `floor`, `raw`, `bodies`, `reserved`,
`allocated`, `total`, `pinned`, `retiring`, `overage`, `floor_overage`,
`peak_shortfall`, `peak_overruns`, `members`, `reservations` — and the
boolean `transient`. `S` is the SQL appends' escalation counters since
the daemon started (the SQL memory policy above), with a host or without
one, `null` where the policy does not apply: `steps`, `largest` (bytes),
`last_unix_secs` (`null` before the first step) and `refused`; a client
reads an answer without the key as `null`. `W` is the per-workspace kernel
file watcher table (sorted by canonical `workspace` path; `[]` before any
workspace has entered cold; a client reads an answer without the key as
`null`): each entry carries `workspace` (canonical path), `state`
(`"running"` when the workspace holds a live, complete event feed, or
`"degraded"` when watcher start failed, when a live inotify watcher has
unarmed/incomplete directories — e.g. post-start `ENOSPC` / `MaxFilesWatch`
or `EACCES` — or when its workspace root was replaced under its watch),
`watches` (live kernel watch descriptor count on Linux/Android inotify when
a watcher instance is held, read lock-free via an atomic counter; `null` off
inotify or when watcher start failed), and `cause` (the formatted start
error, unwatched-directory count with the last watcher error, or replaced-root
message when `"degraded"`, else `null`). A start-failed `"degraded"` slot
is sticky until the workspace is unregistered, evicted by budget, or the
daemon is replaced (`mrd daemon --successor` or restart); a live watcher with
incomplete directories clears `"degraded"` automatically if those directories
are later re-armed or removed, and a replaced-root feed retires on the next
borrow. The request reads the controller, the escalation counters, and the
feeds map (with no watcher IPC and never the registry map, engines, or domain
caches), so it answers beside a build or a sweep. `mrd status --residency`
prints `R`, `S` (with or without a report), and `W` (`docs/status.md`, the
residency line).

The ledger retains a selected body's full charge throughout retirement,
including the interval where the local slot already appears cold. Only after
`try_shed` returns may it publish the released charge. Descriptor and raw-lease
destruction use the same ordering. No accounting lock spans loading, waiting
on a local flight, or destruction of retained backing. A member's retirement
race, an oversized load kept out only by another body's retirement
(`Retiring`), and the completion of a failed loading wave or of a load
declared before an overrun was learned (`Settling`) have retryable results
distinct from occupied byte allowance, and so have the waiting oversized
member (`Waiting`) and a load it pauses (`Paused`), above.
The catalog that leases bodies to consumers retries those results against
the same member version, a bounded
number of times with a short pause, before it reports them; it never waits on
occupied allowance, and a paused load it does not report at all. What it
reports for any of the three, for a waiting member that outlasts its 2 s,
and for an overrun
that outlasts the pin's own retry (above), is a transient fault
(`model::catalog::is_transient`): distinct from a backing, identity or parse
failure, and never grounds for reading a newer version. One case is not
transient: occupied allowance that the caller's own leases alone keep the
member out of. The catalog records which members each thread holds leases
on. When a thread that holds leases meets occupied allowance, it asks one
question of the ledger as it stands: would the load still be refused if every
other owner's pins and loads were gone? The held members are charged their
body and raw bytes, each member once however many leases on it the thread
holds, against the allowance above the floor. A load whose declared peak fits
that allowance is then refused when the held bytes plus the peak exceed it.
An oversized load needs the serialized slot, whose exclusivity ends once the
total no longer exceeds the limit; the thread keeps it alone when it holds
the serialized member and the held bytes exceed the allowance. When the
answer is yes, no retry of that request can admit the member while it keeps
its leases, so it is reported as a member fault whose cause names the
allowance. Otherwise other requests' pins or loads are part of what fills the
allowance, and the refusal stays transient whatever the caller holds beside
them. Leases count against the thread that
takes them: a connection's request thread, or the evaluation thread a
Starlark `read()` runs on. No request thread holds a lease across an
evaluation, so the two holdings never combine. Admission
first checks policy and whether reclamation could make room; a certain refusal
does not shed unrelated cache entries. Cached reclaimability and retirement
counters avoid scanning the entire membership map for this decision. Raw-table
capacity contributes to the reclamation bound only when the potentially
removable entries can cross the table's shrink threshold. If pins
or another load still occupy the allowance, it refuses explicitly
rather than waiting while an operation may hold a needed pin. A load larger
than the allowance above the measured floor uses one serialized transient
member; only a second over-budget admission is excluded, never a request that
fits by bytes. Its exclusivity lasts while those retained allocations and
reservations keep the total above the allowance. A completed load whose small
retained body fits releases exclusivity even if a managed raw lease remains;
its old, larger load-peak declaration cannot block another member for a whole
subscription. A genuinely over-budget raw lease still owns exclusivity, while
an untracked raw alias remains charged without owning it. Disabling the limit
suspends enforcement without forgetting outstanding
transient ownership, so re-enabling it cannot stack oversized admissions.
A same-version re-pin can reuse those bytes within that slot, including after
the original descriptor ends. Failed-wave errors retain their reservation
until the error payload is released. Zero budget disables trimming. Floor,
reservation, pin and transient overages remain visible in the ledger report.
Changing a positive allowance trims reclaimable bodies but does not revoke or
retroactively reclassify admitted pins. Raising it until the retained charge
fits releases the previous transient ownership; lowering it does not restore
that historical marker. Such pins remain charged, just as pins admitted under
the higher allowance do. The admission invariant is existing pinned ownership
plus at most one over-budget loading wave, not an instantaneous cap on already
admitted bodies after a resize. Zero is an enforcement pause that preserves an
outstanding marker, rather than a positive allowance that proves a charge fits.
Migration of every escaping owner remains required at the daemon activation
boundary; load-peak sizing is the length rule above and the substrate's
charge is the host floor above.

A load-peak declaration can be a function of the raw length only because a
document's retained tree and its parse staging grow linearly with its bytes,
for every shape. Two representations hold that. A node's `hpath` is a shared
reference to its governing section's chain, and a section's chain holds
references to its ancestors' heading texts; each heading text is stored once,
so a long heading over many small leaves costs one reference per leaf, not a
copy of the heading. The parser keeps the cells that pad a table row out to
its header's width as one marker per row and expands them only as events,
with the same ranges and the same per-table limit on padded cells, so a wide
header over short rows stages one item per row, not one per missing cell.
Neither changes a parse result, a `node_rev`, or any served byte.

The doors keep that sharing. A wire hpath segment (`wire::HpathSeg.h`) is a
shared reference to heading text, and every heading address a door derives
from the tree — a toc row, the read face's address facts, a write plan's
section index — takes its segments by reference from the section chains. A
one-section read and a write plan therefore stage memory in proportion to the
page, not to rows times chain length. Matching a selector against those
addresses compares each distinct shared segment once per depth, not once per
row. An answer that itself lists every row's address (a whole-page `toc` or
`read`) is as large as its contract makes it. None of this changes a served
byte.

The policy plane keeps it as well. The facts a write's checks evaluate — a
pack's node facts and a change's before and after facts and its changed
sections — hold each node's heading path as that node's shared chain, and
the diff that finds the changed sections keys its maps by the chain. The
section index a `check_write` rebuild resolves against holds one copy of each
section's own title, at most the page's bytes, and its chains share those
copies. A Starlark value built from those facts allocates each distinct
heading segment once per evaluation: a segment is one stored text, so the
before and the after state, each duplicate heading and each edge target
bring their own, which stays in proportion to the pages read;
every node still receives its own `hpath` list of strings, so a predicate
observes exactly what it did. A script put that threads an entry token takes
the file's rev, or matches its one addressed section against the shared toc
rows, without rendering the page's toc. A write under an admitted pack and an
armed law therefore stages its checks in proportion to the page.

The SQL projection keeps it until the rows reach `DuckDB`. While it stages a
page's rows, a section holds only its own address segment, rendered once, and
a reference to its parent section's row; a task or body row holds a reference
to its governing section's row. Each row's `hpath` text is rendered from those
references when that row is loaded, one row at a time, and dropped once loaded.
So the projection stages a page in proportion to the page. The `hpath` columns,
their text, the cache's tables and every query are unchanged. The text
`DuckDB` stores for an amplifying page (rows times chain length) sits on disk
and in `DuckDB`'s buffer pool, whose size the SQL memory policy above
bounds; the load's transient peak is not under that limit.

At admission and after releasing operation pins, shed an overrun's body
first, then the least recently used unpinned member versions across all
workspaces, until the charged total fits. The periodic reaper is a backstop, not the only enforcement point.
Touch recency on a consumer's read, not during index maintenance, persistence
or a full scan: a scan streams through the cache without making the whole
corpus hot. Reserve and account for concurrent hydration and rebuild work;
single-flight hydration of one version cannot allocate N copies for N readers.
An operation may retain a generation's descriptors and byte handles while
pinning only the document bodies it is using. A generation lease does not
keep its entire parsed corpus in RAM. Release a body's charge only when its
last RAM owner releases it; cold descriptors and their backing handles remain
charged as metadata until their last owner releases them.

The non-sheddable substrate grows with membership; it is not a constant or
free headroom. If it alone exceeds the budget, report its measured floor and
the unmet amount. An individual document larger than the remaining allowance
serves through a serialized, explicitly charged transient slot and is dropped
after use; it cannot silently raise the cache limit. The same accounting
must expose pinned/transient overage. Admission bounds overlapping work, and
completion immediately reclaims it. These exceptions are not a promise that
arbitrarily small budgets bound RSS; acceptance chooses a budget above the
measured floor and states transient peaks separately.

**Every reachable member version must survive shedding.** A path, digest and
length prove identity but cannot reconstruct an overwritten or removed file.
Before freeing the last raw RAM copy of a serving slot or watcher baseline,
preserve its exact bytes in the same private, digest-verified backing store
outside the hash domain. This obligation applies to subscribed and
unsubscribed roots, including their current resident serving generation and
older generations held by an operation. A hot document and the same baseline
version share one raw body; they do not need separate stores.

Backing handles are reference-counted by member version and retained until
the last serving descriptor, watcher baseline or operation reference ends.
Publishing a newer engine releases only the registry's old-generation
reference; it cannot invalidate a descriptor still held by an earlier entry.
Advancing a watcher releases only its old-baseline reference. A cold entry
generation therefore keeps its historical bytes after both advances, without
keeping its parsed documents in RAM. Current source bytes cannot stand in for
a different retained version.

Whole-workspace eviction likewise releases its warm-state references, not
outstanding generation leases or their backing. Attempt-owned references end
at the answer, fault or cancellation under the existing entry contract.
Backing then remains only for other reachable owners: no completed-attempt
history, cross-request as-of lookup or restart authority is introduced.

A compatible §6.9 snapshot record may supply a backing handle only while its
exact verified record remains readable for that handle's whole lifetime.
Keep the record's underlying storage alive across snapshot replacement and
GC, or copy its raw bytes into the shared store before relinquishing it. A
revocable path/offset lookup, an optional cache hit, or an older snapshot's
mere existence is not backing. Cache absence must never force a previously
served generation to change its bytes.

The backing store is registry-owned, process-local spill: bounded streaming
records in immutable segments, indexed by digest/offset/length with a record
checksum. `fs` receives a byte-source capability; it does not acquire registry
or cache dependencies. Publish a handle only after its complete record can
be read and checked. Keep a segment while any serving descriptor, baseline or
operation references it; reclaim obsolete segments, compacting live records
in bounded chunks without invalidating live handles. The daemon's host keeps its store under `<cache-root>/registry/backing/` as a
process-scoped directory (`raw-<pid>-<time>-<serial>`) held under an exclusive
advisory directory lock (`DrawerLock`). A daemon that holds the singleton lock at its start, with a host or
without, removes every `raw-<pid>-*` directory whose lock is unheld, whoever
holds that pid number now; a successor still warming holds its store's lock.
A successor at its start, holding no singleton lock, removes only those whose
owning process is also confirmed dead (`ESRCH`). A
successor that is interrupted or fails before handover commit closes its store against
further writes and removes its own directory immediately. A resident that
handed over removes its own as it exits. The serving daemon's
reaper sweeps dead-process, unlocked `raw-<pid>-*` directories on each reap
pass so `SIGKILL` or crash debris is reclaimed without restarting the resident.

The raw-store primitive (`crates/registry/src/raw_store.rs`) retains identity,
length and a relocatable record handle, never a second in-memory body. Its
deduplication index holds weak references, so it cannot keep obsolete versions
alive. Appends may shard across a fixed set of digest-keyed writer stripes so
concurrent writers for distinct digests write and verify independent segment
files in parallel while concurrent retentions of the same digest still
serialize on one stripe and publish one physical record; compaction locks all
stripes in fixed order before relocating live records. Reads verify the record
framing, checksum and content digest; an error is a fallible read, never
absence or a live-source fallback. Compaction writes
and verifies all replacement records before moving handles, while readers
retain the exact segment they opened. The owner explicitly runs reclamation;
no background worker or startup recovery grants old segments authority.
Normal last-owner release removes owned segments and the private store
directory. Crash debris belongs to the enclosing disposable-cache lifecycle.

Process death invalidates handles; a new process observes disk by §6.5 and
does not treat spill as journal authority. Missing, truncated or corrupt
required backing must recover the same verified version from another source
or fault the dependent read, run target or classification. It cannot freshen
a bound generation, advance the ring, or silently rebase. A failed spill write
leaves the last raw body charged and resident: do not publish an unbacked cold
slot. Report the unsatisfied budget and stop admitting more cache bodies until
it can be shed. These failures may reduce availability or exceed the memory
target; correct refusal is not successful bounded service.

On a change to a cold baseline member, load and verify its before bytes from
the backing handle, and its after bytes against the newly observed leaf.
Use the existing `wire-serve` classifier and reaction feeder on those two
documents: node deltas, remove/rename/rescope ruling, invalid-UTF-8 handling
and `HOOKS.md` invalidation keep their semantics. Under the existing write
flock and memo/ring lock order, publish the frame and advance the baseline
together; release the old handle afterwards. Shedding itself emits no frame,
increments no seq, changes no instance, and requests no resync. Frame
enumeration limits do not permit skipping reactions for unenumerated movers;
large change sets must process their before/after pairs in bounded batches.

The watcher retains baseline versions through `model::bytes::ByteRetention`:
the host supplies immutable `RetainedBytes` descriptors and a fallible
`ByteLease` for each read. The lease owns the bytes and their accounting for
the whole borrow. `fs::Watcher` keeps membership and digests separately from
those leases, verifies identity before using loaded bytes, and never falls
back to the current source for a baseline fault. Without a host retention
provider the in-process watcher keeps the same eager bytes. A registry built
through a residency host gives every workspace ring the host's one retention
provider, over the controller and backing store its engine generations use,
so a baseline version and a serving slot of the same bytes are one controller
member and one backing record.

Reconciliation prepares every replacement baseline handle and loads the
required before bytes before allocating a sequence or publishing a frame.
Prepared handles commit with the baseline/root/scope transition only after
all fallible work succeeds. A late retain or read failure leaves the old
baseline, ring sequence and frames intact, so retry classifies the same
transition. The registry's controller-backed retention adapter supplies this
capability under the load-peak rule above, and pins each baseline version
through the catalog's admission and retry, so a refused baseline load reaches
the watcher as the transient fault a serving read gets
(`model::catalog::is_transient`), distinct from a backing fault, and the
reconcile, which keeps its old baseline on any error, retries it. Enabling it in the daemon also
requires the shared substrate accounting, bounded change staging, backing
parent lifecycle and serving/SQL ownership migration above; the capability
alone does not activate or establish the process budget.

**Limits of the bound.** A body budget cannot impose a constant bound on
growing membership/roots, name rows, memo/feed state, backing handles or
overlapping retained generations. Another root adds metadata even when its
bodies share the global allowance. Protected ring payloads are charged, but
the ring's independent frame-count horizon is not a byte limit. Oversized
documents, operation pins and retained multi-file plan/effect payloads may
cause the stated transient/floor overage. A read that holds one such
oversized body and needs a second is refused, not served. Allocator-retained pages, stacks,
compiled modules and native/SQL memory remain outside the controller; a SQL
setting does not establish process RSS. Failed spill, finite disk capacity,
backing I/O latency and indefinite source churn can prevent progress or the
memory target. Report each limit rather than labelling refusal as acceptance.

A remainder measured by subtracting bodies from one eager corpus is neither
the redesigned metadata floor nor a sizing constant. Select the host budget
from the combined SQL/subscription/change-stream soak, including overlapping
generations and a second subscribed root, against the decimal
4,000,000,000-byte RSS+swap line (§6.9).

### 6.5 Restart — the disposable checkpoint

Requirement 2 — "the engine knows, it does not re-ask" — binds across ordinary
daemon restarts. So the engine may hold a checksummed, disposable derived index
outside the hash domain (git-index class): the checkpoint.

- **Identity tuple:** `(workspace_uuid, domain_version, hash law, tree_root,
  journal_instance, journal_seq)`. Any field mismatch forces exactly one loud,
  labeled re-baseline. `domain_version` and the hash law stop a checkpoint
  outliving a hash-law change (the §4.2 cutover changes the interior
  encoding); the journal cursor pair is the replay point. No package, SQL
  schema or parse-cache generation is in the tuple: the rows are leaf digests,
  stat keys, watermarks and a cursor, which none of those generations changes,
  so a release or a SQL schema bump keeps the checkpoint.
- **Restart replay** needs a journal that qualifies for this gap: (1) coverage
  complete, gap start to end; (2) the instrument carries a loss signal and
  raised none — silence from an instrument without loss signaling qualifies
  nothing; (3) per-file granularity; (4) its own contract treats a clean,
  loss-signal-free window as definitive, so an instrument whose docs direct
  rescans regardless fails. Then one journaled change = one file read and
  hashed, zero unchanged members statted, no cold rebuild. One instrument
  qualifies today: the live §6.4 watcher across an engine-cold, process-alive
  gap with no overflow raised. No persisted instrument known qualifies:
  FSEvents fails (2) and (4) by Apple's own guide, btrfs/ZFS fail portability
  and enumeration. An instrument qualifies by meeting these four conditions,
  never by being called a journal.
- **A replay the rescan ladder ends covers nothing.** A journaled edit of the
  domain config stops the replay before any path is applied, so the rows are the
  old config's. A frame with a `rescope` or an `overflow` names less than moved
  (`wire-contract.md` § A.9), so requirement 1 fails and it ends the replay the
  same way. The rows stay untrusted, and the pre-serve pass below runs.
- **Where no qualifying journal covers the gap** (today, every process death) a
  sound checkpoint restores every row **untrusted**: no row serves, and no
  answer derives from one, until one §6.2-governed pass has covered the full
  member set — a pre-serve barrier, so lazy, deferred or post-first-serve
  verification is refused. The restore runs inside the workspace's §6.4 cold
  entry, after the watcher is armed, so the pass is an observation with the
  feed behind it: the pass sees what changed before the arm completed, and
  the dirty set records what changes after it. The pass is one stat per
  member as the floor (the
  160 ms figure at 29.7k members measures this stat pass alone) plus the
  watermark law's re-reads. A row racily clean at save — recorded mtime within
  one calibrated granularity unit of the checkpoint's saved watermark — is
  re-read or restored pre-spoiled, never trusted on stat-match, under §6.2's
  identity-fence and suspect rules. The re-read count is published; rows
  outside the window cost zero bytes. Counter equation: reads = hashes = movers +
  watermark-window re-reads; stats = member count, once, before first serve.
- **Parses are not gated by this law:** the checkpoint carries leaf digests and
  the tree, never parsed documents, so those counters and the 160 ms govern the
  resident-tree restore (the guard/currency plane). The separate disposable
  document cache (§6.9) removes unchanged-document parsing; it does not remove
  this barrier.
- A soundness mismatch forces one loud, labeled cold re-baseline. A cursor that
  cannot anchor forces one labeled warm re-baseline: replay is forfeited, the
  object retained. The residual stat term remains: requirement 1 is only
  partially satisfied at restart, never on the warm path.
- **Markdown stays the sole truth, always.** The §0 ban on trusted snapshots
  stands: this object is allowed only while loud-discard and identity-binding
  hold.
- **Format ordering:** the checkpoint format is downstream of the §4.2
  encoding — never persist what the next step replaces.
- **Storage site:** one file per workspace in its own stable drawer,
  `checkpoint-v2`, under the workspace's drawer bucket beside the SQL drawer
  and `parsed-v1`, written atomically, read whole. Its compatibility is its
  own format tag and the soundness fields, never the package or SQL version
  segment the SQL drawer rides. It carries the normal registration sentinel,
  so listing, clean, GC and `unregister` see it. The drawer is outside every
  hash domain — the §6.4 cookie's floor — so the checkpoint cannot move a root
  or break a held token.
- **No checkpoint is the cold fill, and it is logged.** A workspace with no
  file (its first start, a discard, an unclean exit before any save) logs one
  line naming the workspace and the drawer, and fills at its first
  observation: every member is read and hashed once, in parallel across
  members, each under §6.2's per-member stable-read law. That read is the
  limit: it runs under the workspace memo, so write doors on that root refuse
  `workspace_busy` and reads wait until it lands.
- **Two questions, two instruments.** A checkpoint records the past, never the
  present, so its trust splits in two. *Lawfulness* (may these rows enter as
  hypotheses?) is decided once at restore by the soundness fields —
  `workspace_uuid`, `domain_version`, the hash law and the `tree_root`
  binding, never the journal cursor pair. A mismatch discards
  the object whole, loudly, labeled per field: the **cold** re-baseline.
  *Currency* (may a row serve?) the checkpoint never answers, and never
  wholesale: only the §6.2 trust close does, row by row.
- **The journal pair is neither — it is a cursor** (§6.3's landed cursor law),
  never an identity field. A cursor that anchors buys replay; one that cannot
  anchor forfeits replay only: the object is kept and its rows still enter as
  hypotheses — the **warm** re-baseline, which rebuilds currency from zero
  trust, not zero bytes. The warm event fires on **every** ordinary process
  restart, since `wire-contract.md` §7.1 persists no epoch fact; the git-index
  class discards nothing at a gap, it re-verifies by stat.

### 6.6 Fingerprint history ring

`diff(from_fingerprint, to_fingerprint)` needs the frames behind old
fingerprints; clients hold only the token. The daemon keeps a bounded in-memory
ring of recent `DeltaFrame`s (`RootRing`, `wire-serve/src/ring.rs`); `diff`
replays between two roots, and a fingerprint outside the ring answers
`fingerprint_unknown` → full resync (re-derive, never wrong data). Detection is
event-fed, with the poll surviving as fallback clock; frames and the ring's
bound are unchanged. At the §4.2.5 cutover the ring re-baselines at a labeled
epoch boundary, never a silent chain break.

### 6.7 The serve-path currency consumers — one instrument, vouch first

**Motive, measured.** A consumer left on the §6.2 floor unconditionally burns
~66–85 CPU-seconds per 60 wall-seconds on a 37.8k-member corpus, nearly all of
it floor passes — the domain walk plus one `lstat` per member.

> **The law.** Every standing currency question in the daemon is answered by
> the workspace's one resident memo (§6.1) through the §6.4 vouch, at the grade
> the question needs. The §6.2 extent-refresh floor answers only a named miss —
> no live feed, cookie `Unproven`/`Refused`, a doubt collapse, an untrusted
> memo, no baseline, a guard-grade question on a stream that does not prove
> order (§6.4) — and never on a timer against a healthy feed. A stat
> signature or other evidence-grade instrument may gate pure-latency work (the
> prewarm's standing license), never the content root: a served answer is
> always stamped with a root folded from content digests — the overlay's
> read-and-hashed leaves, or the floor's.

Two grades, bound to their consumers:

| Consumer | Question | Grade | Instrument |
|---|---|---|---|
| warm read pass — read family, `sql`, `script` entry (`Registry::warm_or_build`, cheap half) | engine current now? | current-as-of-the-question | cookie barrier (with its look at any unwatched subtree, §6.4) → take-and-apply → `Trusted` → overlay fold (`Registry::currency_refresh`); floor on a named miss. The barrier makes the stamp current for the ambient premise tokens a read mints (`wire-contract.md` §5.4 and its §2 mint law); it costs one sentinel write plus delivery, bounded by the door cookie budget |
| `wire-contract.md` § A.11 post-result `live` | did the corpus move past the rows? | current-as-of-the-question | same call, same vouch |
| `wire-contract.md` §4.7 scoped mint (`fingerprint {scope}`) | the scope's token now? | current-as-of-the-question | **file scope:** computed directly from that record's settled bytes (`model::leaf_digest`) and `Domain::load`'s version (`fs::file_scope_token`), without acquiring the workspace memo lock or running a whole-tree currency pass — byte-identical to `DomainCache::scope_token`. **folder scope** (and bare root mint): same call, same vouch; the scope folds from the memo under its lock (`Registry::currency_refresh_with`). A mint is a premise a write door re-checks at door grade, so it needs no grade above the read family's |
| wire write door `root_before` (`splice`, `splice_set`, `create`, `remove`) | §6.1 commit-instant chain head | chain head + record bytes | `DoorPlane::chain_head` reads the resident memo's folded head at the commit instant without a cookie barrier or whole-tree walk, and never walks under the flock: a memo that holds no observation is seeded right before the flock (`Registry::door_pair_within` / `ensure_memo_filled`, and `DoorFeed::refresh` when called), and one still without refuses `workspace_busy`; a root or folder premise first refreshes the memo right before the flock, runs one bounded vouched probe (`DoorFeed::vouch_wide`, capped at `DETECT_CADENCE`) under the flock on an ordered live feed (dropping the flock to refresh once more outside it on a miss), and applies pending changes in the commit's one memo hold (§6.1; `remove` always runs a bounded vouched observation under the flock, never a walk — on a stream that does not prove order, and on its last attempt, it first runs the full observation right before the flock and settles what the feed delivered since under the flock, with a degraded window for non-daemon writers on failed or unordered streams where no in-flock barrier exists, §6.8), file-scoped premises check the file's live bytes on disk, and premise-less writes re-verify their pre-lock loaded bytes under the commit lock (refusing `write_conflict` on drift). `root_after` is the commit's own overlay |
| `script` commit leg and run plane delta-mint bracket `root_before` | the settled chain head after the §6.1 door-entry observation | unlocked premise guard + bounded vouched probe under flock | when `if_root` or a folder/root-scoped premise is carried, the door runs `Registry::door_observation` (`DoorFeed::refresh`) UNLOCKED right before acquiring `.meridian/write.lock` (so whole-tree premises never false-pass on an unvouched or unordered feed while keeping floor sweeps strictly off the write lock). Under `.meridian/write.lock`, `DoorPlane::observe` runs only the bounded vouched probe (`Registry::door_observation_vouched`, recording `door.vouched` or `door.unvouched`; skipped on unordered streams per §6.4) and settles small deltas inline — never running a full-corpus floor sweep under `.meridian/write.lock`. The bracket's `root_after` is the commit's own overlay |
| prewarm quiet check | may this sweep be skipped? | latency-only | O(1), no cookie: nothing pending after take-and-apply, memo `Trusted`, cached served fold == the engine's stamp. `domain_stat_signature` walk survives only with no live feed (`FeedSlot::Failed`), under the quiet backoff |
| `wire-contract.md` §4.7 detect pre-check (`WorkspaceRing::detect`) | root or scope moved since baseline? | latency-only + fallback clock | the same O(1) quiet check through the shared memo, against the baseline's root and its scope: a config can move the scope and no leaf. §6.6's poll survives: even under a quiet vouch the backstop runs once per `DETECT_FLOOR_CADENCE` (30 s) and never sooner than the previous walk took from its end (`next_walk_at`, capping walks at a 50% duty cycle) — the push plane's guard against silent capture loss. The backstop is a stat pass that holds no memo lock across its I/O: it snapshots the memo's member keys under the lock (`DomainCache::backstop_snapshot`), walks and stats the domain unlocked, reads bytes only for members the floor would not trust on a key match (`fs::backstop_movers`), and hands every disagreement to the feed as a dirty hint (§6.4 additional-feed door). It re-reads the domain config unlocked first; a config the memo has not observed (including a non-member legacy config, which raises no member event) marks `vouch-failure`, and the observation becomes the full sweep. The cycle's vouched observation then applies the hints at O(dirty). A hint only adds work and never grants trust. Without a live feed there is nothing to hint into, and the backstop is the true floor, as before. A floor held under the shared memo on a 63k-member root parks every reader for the whole sweep |

**The named document.** On a feed whose source does not prove order (§6.4), a
named-document read (`toc`, `cat`, `extract`, `read`) or scoped mint that
falls through to the whole-tree currency pass stats that path before its pass
(`Registry::sight_named`). The memo's record stands when it is the same file
under the §6.2 trust decision: the same `lstat` key on a record outside the
racy window, or absent on both sides. Otherwise the path goes to the feed as
a dirty hint (§6.4 additional-feed door), the pass's take-and-apply re-reads
that one member, the root moves, and the incremental pass serves the document
as it stands on disk. The cost is one `lstat` and one short memo lock per
fall-through request. A hint only adds work and never grants trust. On an
ordered source (inotify, or the macOS helper) the check does not run: `Seen`
already covers the document.

**Named reads depend on the named record.** A request that names one record
depends on that record's bytes (and, for `read`, the bytes of the records its
lock block pins) rather than a whole-tree currency pass (ruling C1). When a
warm workspace holds a resident generation and published memo, the workspace
directory still exists on disk **without having been replaced** (the live feed
has not lost its root via `root_lost`, and on Unix the directory's `(dev, ino)`
identity still matches the resident generation and live feed), and
`meridian/domain.md` still matches `engine.leaves` (with
no legacy `mdfs_config.yaml` present on disk), a named-document read (`toc`,
`cat`, `extract`, `read`) **first** samples the workspace chain's current head
root (from the workspace memo via `try_lock`, else its lock-free mirror,
falling back to `engine.at_fingerprint`; kicking a single-flight background
warm when a large batch is pending on the live feed and no rebuild is active)
**before** reading any file bytes from disk. Sampling the head before the
bytes forbids serving an older body under a newer root, so a guarded `put`
carrying that root cannot overwrite a concurrent door write; in the commit's
memo hold (§6.1), a write whose root or folder guard covers its target also
compares that target's live on-disk leaf digest against the resident memo and
absorbs an unabsorbed outside edit before checking the guard, refusing
`fingerprint_mismatch` instead of overwriting it. A `read.named_disk` read also hints the named path
to the live feed as dirty without acquiring the memo lock. The read then takes
one of two zero-rebuild paths without waiting on the memo, a warm flight, or
the whole-tree currency pass — even when the feed is in doubt or guard
currency is not `Trusted`:

- **Resident hit (`read.last_vouched`):** when the named document is a regular
  file with no symlink ancestors matching `engine.leaves[rel]` byte-for-byte
  and — for `read` (`NamedReadPins::CheckTargets`) — every ambient pin target
  in its lock block also matches `engine.leaves` on disk, the read serves
  immediately from the resident generation with zero disk parse.
- **Single-file disk serve (`read.named_disk`):** when the named document
  moved, appeared (new in-domain or out-of-domain file), or was removed on
  disk relative to `engine.leaves` — or when a resolved ambient pin target for
  `read` moved on disk — the read loads and parses that one file directly from
  disk (returning the exact per-file `file_not_found`, `invalid_utf8`, or
  folder `io_error` frame on miss/fault), computing `file_rev`, `node_rev`,
  `sec_rev`, `prop_rev`, and section `fp1.…` tokens from the live bytes and
  stamping the pre-sampled chain head root (`wire-contract.md` § A.3). For
  `read`, if the parsed document carries both a `meridian-lock` block and
  `[[target#^block]]` links, it checks hash-domain membership for paths absent
  from `engine.leaves` (so newly created in-domain pages colour their pins and
  out-of-domain pages stay undecorated), classifies self-pins against the live
  parsed document, and classifies resolved ambient pin targets against the
  resident generation when unchanged or against that target's live on-disk
  document when modified (provided its frontmatter aliases did not change); an
  unresolved, deleted, non-UTF-8, symlinked, or alias-changed ambient pin
  target falls through to the full pass.

A moved, added, or removed `meridian/domain.md`, a legacy `mdfs_config.yaml`,
a cold, vanished, or replaced workspace root (where the live feed lost its
root, its Unix `(dev, ino)` root identity changed — collapsing `root_lost` on
every Unix backend — or its published memo's Unix `(dev, ino)` moved or was
retired, including under `FeedSlot::Failed`), or an unresolved/deleted/alias-changed ambient
pin target on `read` falls through to `sight_named` and the full
`warm_or_build` pass; retiring a replaced root also clears the workspace's
stale `served_mirrors` and `engines` entries so no subsequent named read or
write door stamps or folds onto the replaced root's head. A
file-scope `fingerprint {scope}` mint
(`fs::file_scope_token`) likewise computes its token directly from that file's
settled bytes and the domain config's version without acquiring the workspace
memo lock or running a whole-tree pass, producing a token byte-identical to
`DomainCache::scope_token`; folder-scope and bare root mints stay on the
whole-tree pass. A reader or file-scope minter of a named record does not pay
for or learn of an unrelated moved or unreadable file elsewhere in the tree;
whole-tree requests (`root`, `diff`, `links`, `walk`, `pins`, `sql`, and
folder-scope or bare `fingerprint`) run the full currency pass and surface Law
A-3c corpus refusals.

**File-scoped premise verification off the write flock.** A write door carrying
multiple premises (notably `script` touch-set commits, which mint one premise
per glob-matched member) pre-verifies file premises UNLOCKED during
`WriteCacheHandle::refresh` before acquiring `.meridian/write.lock`: it sorts
premises widest-first, validates premise grammar, captures a filesystem
watermark plus an `O(1)` `DomainCache::backstop_snapshot` (`instance_id`,
`leaf_seq`, `pending_losses`, `overlay_scope`, and calibration), and verifies
each file against live disk (`BackstopSnapshot::trusted_guarded_read` when its
`StatKey` matches outside the §6.2 racy window, otherwise
`fs::read_guarded_leaf` + `fs::tree_holds_file`). Only files whose live digest
equals `BackstopSnapshot::leaf_digest` (settled) and match their premise are
omitted from `always_check`. Under `.meridian/write.lock`, inside
`WriteCacheHandle::hold`:

- When `DoorFeed::vouch_for_premises` completes a fresh hold-instant ordered,
  non-degraded cookie probe right before locking the memo, and `instance_id`,
  `pending_losses`, `overlay_scope`, and the domain-config blake3 leaf
  digests are unchanged, `GuardCurrency::Trusted`, `collisions` is empty, and
  `DomainCache::changed_paths_since(pre_leaf_seq)` returns the exact changed
  paths, the door re-verifies only those changed paths (plus `always_check`
  and `absorbed` targets) — keeping `flock.hold.door` independent of the glob
  match count with no shared cross-thread vouch state.
- Otherwise (failed watcher, unwatched directory, unordered FSEvents stream,
  cookie miss, bare in-process door, or evicted change log), the door
  re-reads any moved, racy, or uncalibrated files into `GuardedFiles` BEFORE
  acquiring `Mutex<DomainCache>`, then inside the memo hold verifies
  `fs::tree_holds_file`, collisions, and `DomainCache::trusts_guarded_read`
  (re-reading live bytes only on a concurrent race). Unreported edits and
  parent-directory symlink swaps are still refused under a failed watcher with
  zero corpus byte reads under `Mutex<DomainCache>` for settled unchanged
  files.

The domain-config digests (`meridian/domain.md`, `mdfs_config.yaml`) are read
as `Domain::load` reads them: without waiting on a pipe, socket, or device, and
with absence (`ENOENT`) the only "no config". Any other read failure — `ENXIO`
for a non-regular file, `ENOTDIR` when `meridian` is a regular file — is an
error: pre-verification is skipped, an under-lock re-read counts as "config
changed", and the locked door refuses with the `io_error` `Domain::load` gives.

**Standalone write pre-flight.** `check_write` mints no fingerprint. It loads
the named file directly from disk as `splice` does and resolves the candidate's
definitions from disk. It needs neither a resident generation nor a currency
pass, even when the named file itself changed (wire § A.3).

**The cookie holdoff (posture, both doors).** Each barrier attempt starts its
sighting deadline (and unwatched-subtree look budget) only after its sentinel
write completes (or, on the macOS helper, after the fence request is sent),
never before `cookie_dir_ready`, `ensure_cookie_watch`, or `std::fs::write`, so
a filesystem write stall longer than `timeout` does not consume the watcher
sighting budget or time out the cookie by itself; Linux cookie-watch re-arm IPC
(`ensure_cookie_watch`) keeps its own per-attempt bounded timeout. Before
declaring a `CookieTimeout`, a barrier (`doubt_on_timeout = true`) makes one
retry within its `timeout` sighting budget (`timeout / 2` per attempt) when the
first attempt times out with no standing doubt, root loss, concurrent feed
loss, or holdoff; the retry accepts sighting either the first or second
sentinel once `losses` is unchanged. A `CookieTimeout`
collapse is sticky doubt until the next take, which converts it to a full sweep
and clears it. Ruled posture: the barrier answers `Unproven` at once for
`COOKIE_HOLDOFF` (60 s) and one probe per window re-tests the stream, so a dead
watcher costs at most one timeout per window per workspace.

**Foreign domain-config edits collapse the vouch.** `meridian/domain.md`
governs membership and version, and the overlay fold serves both from the last
observation (`scope_seen`). The feed apply therefore escalates a dirty path
equal to `fs::domain::DOMAIN_CONFIG_PATH` to the Sweep
rung (§6.4 ladder: memo kept, loss noted, next observation the full walk under
the fresh config), unless the memo already holds both the file's leaf and the
rules it states: the echo of a governed write, which imposed them in one act
(§6.1). A matching leaf alone is no echo. The member-read loop never passes
`meridian/domain.md` into `absorb_leaf` or `absorb_remove`: any divergence or
absence observed after the echo check (whether off-lock or synchronous, or on
directory removal) escalates to `RescanCause::DomainConfig` with a noted loss,
never landing a mutated or absent config leaf under a superseded scope.

**An observation stands on one scope.** It loads the scope and then reads the
members, so an edit of the config between the two would leave the new config's
leaf under the old rules. After its reads a pass compares the scope on disk
with the one it ran under. When they differ, an unlocked sweep does not commit
and a locked pass runs again; after a fixed number of passes either refuses
`WouldBlock`, transient. A guard bracket refuses it as the config change it is.
The memo takes nothing of a pass that did not stand on one scope.

**The watch plane classifies off the resident memo** — the §6.6 direction,
frame-parity gated. The alternative — one full corpus snapshot of every
member's bytes per external batch — measured ~1/s under foreign writes.

- **The watch root is the root last told.** Quiet is one comparison, the memo's
  root and scope against the watch's. Every change is a step from the watch root:
  the paths whose leaf in the memo is not their leaf there. Taking a step moves
  the watch root at once, in the same hold of the ring that records or numbers
  its frame, so no frame starts anywhere but at the ring's tip. A member whose
  retained body is not the one at the watch root is kept by name with its leaf
  there (`WatchState::behind`), and its body is read later: bodies lag, leaves
  do not.
- On a moved root or a moved scope the steady-state detect cycle mints the frame
  UNLOCKED before taking the workspace flock: it takes an `O(1)` `LeafSnapshot`
  plus root and scope under one brief memo lock hold (`raw_observation_at`) and
  materializes the `String`-keyed view after releasing `Mutex<DomainCache>`, copies only the lightweight baseline entry handles for movers under
  a brief ring-state lock, and runs verified disk reads, `RawStore` retention,
  wire classification, and batched armed reaction hook evaluation (`ArmedBatch`,
  parsing the armed artifact and each firing rule page at most once per batch)
  off `.meridian/write.lock` and `ring.state`. It then takes the workspace flock,
  runs a bounded vouched probe (`door_observation_vouched`), verifies that the
  memo is still at the minted root and the watch at its start, and publishes in
  O(movers); retired baseline handles drop after the locks are released. When
  either moved, or a mover was mid-write, the cycle goes round once more; on the
  second round it goes on to the flock and numbers what the memo holds, as a
  write door does (even with nothing staged if a mover is still mid-write), so
  outside edits that keep coming delay a frame by one round, never for good.
  During a synchronous `WorkspaceRing::cycle` floor pass, `cycle` drains open
  places between the unlocked `backstop` and `door_observation` passes and after
  `door_observation`, counting at most one off-disk wait per cycle per hole. On
  the daemon path, `mrd-backstop` runs `backstop` and `door_observation` off
  `cycle_gate` so `mrd-detect` can drain open places and publish ordinary edits
  independently while the walk is in flight, and `mrd-backstop` drains open
  places upon acquiring `cycle_gate` (and again after re-acquiring on a round-2
  retry).
- A write door's settle step (`WorkspaceRing::settle`) brings the watch root onto
  the memo before the commit's bytes land. It classifies movers in `O(moved)`
  via `DomainCache::root_moves_plan` (`WatchState::step_moved`) without cloning
  the full leaf map under the memo lock — including after an overlapped commit
  whose `chain_root` differs from the memo's served root, because `chain_root`
  records the folded root alongside its ahead paths in the root-history table —
  falling back to an `O(1)`
  `LeafSnapshot` materialized off the memo lock only when the watch root is
  outside the leaf-change log or carries blind entries. With no reader
  (`read_through` is `None`), a settle step moves the watch root and marks the
  place evicted (`RootRing::skip_unread`), keeping no open place or old bodies.
  Otherwise, an outside change of at most 16 movers
  and 512 KiB, by file metadata and held bodies, is told inline. Any other takes
  its place on the ring without its frame (`RootRing::reserve`): its `seq`, its
  two roots, its movers with both leaves, and the handles of the bodies before
  it. So does one behind a place still open (built and reserved in one ring-state
  hold), and one with a file mid-write (refreshing held bodies under the
  ring-state hold before reserving). The
  watch root is then at the door's head, and the next door compares two roots.
  The next cycle, prime or handover flush mints the open places in order with no
  lock held (`WorkspaceRing::drain`; one question below takes a brief flock). A
  mover whose bytes are gone from disk by then is told without rev or nodes. When the cycle had staged the same change
  before the door numbered it, that frame, its bytes read before the commit,
  goes in. `RootRing::frames_after` serves nothing from an open place on, and
  `RootRing::batches_between` answers `root_unknown` across one. Stored frames
  are reference-counted (`Arc<DeltaFrame>`). A place a live
  subscription was not served yet, open or told, stays past the ring's 256, up to
  `UNREAD_BOUND` places and `UNREAD_BYTES_BOUND` bytes (`frame_heap`); with
  nobody reading it goes at 256. A live subscription behind
  an evicted place is closed (`WorkspaceRing::frames_for`), and the client
  resyncs.
- The armed hooks take each outside change once, also when its frame is minted
  late. Before a write door renames or unlinks its files, when an open place or
  hook debt exists, it hands its loaded pre-commit bytes to the ring so matching
  open places mint from the burst's own bytes (no hook on the door's edit, no
  flock wait for commits). The step's own bytes come first. Where a commit took
  them without pre-commit bytes, the hooks take the body that commit left, which
  the watch holds or the next numbered step does, never the disk. Rebase and
  commit provenance are decided by per-path body version rather than digest
  equality, so a commit that restores an earlier body never misattributes it to
  an older step. Where only an outside hand took the bytes, the step that tells
  the taking still holds the older body and compares with that; any path told
  without reaching a hook keeps its oldest unfed `before` body as hook debt on
  `WatchState`, settled at the next step, commit, or lagging read of that path.
  A debt entry lives only while `behind` stands at the unfed outside change's
  leaf and inside `scope.domain`: `watch::fill` inserts debt only when
  `behind[P] == Some(step.moved[P].after)` and `scope.domain` contains `P`; when
  a committing door moves, removes, rescopes out, or blindly follows that path
  (including a rescope collapsed into `frame.rescope`, where every live debt
  path is evaluated against its verified `O_NOFOLLOW` disk bytes at
  `behind[P]` before clearing), `record` settles it against `pre_commit` (or a
  non-blocking `O_NOFOLLOW` verified read via `fs::read_member_nofollow` for
  departing/rescoped members, under `Follow::Journal`, `Follow::Whole`, and
  rescoped `Follow::Blind`), retains the verified settled `after` bytes off-lock
  (prepared per path) and absorbs only the paths whose debt `apply_record_debt`
  actually cleared into `watch.watcher` under the state lock before
  `follow_written`/`follow_blind` (so untouched in-scope paths under rescoped
  blind and touched paths under non-rescoped blind advance `watch.watcher` from
  `v0` to `v1` and never double-fire or drop a subsequent revert, while any
  unabsorbed handles drop off `ring.state`), or drops and logs it honestly in
  one place (`WatchState::move_onto` and `WatchState::take_scope` enforce this
  infallibly under the state lock) rather than stranding debt or firing on the
  door's own edit. While a path still stands in `behind`,
  `Behind::read_with_fault` reads via `fs::read_member_nofollow` (never
  following symlinks), prepares each path individually so one failing entry
  never drops other batch bodies, classifies read and
  `prepare_snapshot`/`retention.retain` errors with the shared
  `is_retryable_pin_error` predicate (`model::catalog::is_transient` or
  `Interrupted`/`WouldBlock`/`TimedOut`, excluding lasting
  `ENOSPC`/`EROFS`/`EACCES`/`EIO`/`InvalidData`), and returns the per-path set
  of retryable faults. `drain` preserves debt on retryable `pin_bytes` refusals
  and clears it on lasting backing faults so handover flushes never wedge;
  `flush_drain_only` (for `skipped_io` workspaces) checks `!disk_matches_ring_root`
  before `require_published_cache` and calls `try_abandon_replaced_root_under_flock_within`
  (`LiveOnly`, bounded by the remaining drain deadline) so a persistently broken
  replacement `.meridian` surfaces `IoError` (never wedging quiesce in
  `WorkspaceBusy`) while a healthy replacement honestly abandons dead old-root
  holes/debt before returning `WorkspaceBusy`; on an intact root it refuses `WorkspaceBusy` only
  on open holes, deadline expiry with live debt, or a retryable fault whose
  path still carries live debt in `watch.debt` (never on non-debt
  `watch.behind` faults or lasting retain faults), returning `Ok` when no holes
  or debt remain and `IoError` only on final unreadable or disk-moved debt so
  one broken workspace never blocks succession for healthy ones.
  `flush_subscribed_rings` returns the degraded workspace set
  (`prepared.skipped_io` union any workspace whose quiesced flush logged a
  non-`WorkspaceBusy` `may LOSS` error), and `grant_with_quiesce_bound` passes
  that set into `subscribed_wire` so degraded workspaces emit `root: None` and
  empty `pending_frames` in `pass()` — preventing `adopt_subscribed_baselines`
  from wedging in `SyncOutcome::DiskMoved` against a stale predecessor root and
  preventing `finish_adopted_rings` from seeding stale old-root `pending_frames`
  onto a replacement root.
  So while a place is open no lagging body is read ahead, and once one is told,
  the later steps and the watch that lagged on its old body lag on its new one.
  A file off the disk that nobody told a change of, one saved in place, keeps
  the place open for up to four cycles: its bytes may come back, and no step
  would follow then. Which of the two it was is asked after the read and under
  the workspace flock, so no commit is between its rename and its record; that
  is the one thing the late mint asks for under it, and only when a file was
  overtaken.
- Every write door takes `root_before` from the settled chain head: the wire
  write doors (`splice`, `splice_set`, `create`, `remove`, `lock_write`) with no
  observation of their own (`DoorPlane::chain_head`), and the run plane's
  delta-mint bracket and script doors after a bounded vouched probe that never
  runs a full-corpus floor sweep under `.meridian/write.lock`
  (`DoorPlane::observe`). Recording the commit's frame moves the watch root to
  its `root_after` (`WorkspaceRing::record`): the commit's own leaves, as the
  overlay journal names them (§6.1), absorbing the door's written bytes directly
  so a racing outside overwrite on disk never drops the commit's body (falling
  back to verified disk reads for any path without supplied bytes). Leaves other
  observers moved stay ahead of the watch root, and the detector tells them in a
  frame that chains onto the commit's. With no journal the memo's whole leaf set
  names them. A commit's own files are never told with bytes past its
  `root_after`.
- An ordinary cycle observes vouched-only under the flock
  (`Registry::door_observation_vouched`): cookie probe, take-and-apply, vouch,
  all inside one `DETECT_CADENCE`. Any miss releases the flock and skips the
  cycle; a skip costs latency only. The probe's own timeout neither collapses
  the memo nor starts the cookie holdoff: it grants no trust, and the events it
  waited for still arrive. The backstop cycle (once per `DETECT_FLOOR_CADENCE`,
  and never sooner than the previous walk took from its end via `next_walk_at`,
  capping walks at a 50% duty cycle) and the priming cycle run the full §6.1
  `backstop` + `door_observation` floor UNLOCKED before acquiring
  `.meridian/write.lock`; under the flock they only run the bounded vouched
  probe (never a full-corpus floor sweep under the write lock), only call
  `watch.all_read` when vouched, and anchor `last_floor` to the pre-pass
  timestamp only once the baseline converges. On a stream that does not
  prove order the unlocked pass runs the floor (§6.4), so a write an ordinary
  cycle's sighting ran ahead of is told when its own event arrives, and at the
  latest by the next backstop cycle.
- The classifier diffs those digests against the watcher's retained baseline
  (entries carry a leaf digest and the §6.4 byte handle), reads bytes only for
  movers, and mints the same frames. Renames pair by digest (byte-equality's
  proxy); removed and `unattested` rows parse retained baseline bytes; modified
  rows diff retained-old against read-new.
- A commit already told is no step: recording its frame moved the watch root over
  it, and nothing else decides that a change was told. An old frame on the ring
  that spans the same two roots says nothing about a later change between them.
  A sink that holds no memo names no leaves; its frame's files stay unread, and
  the next outside change names them once more. A successor's silent sync reads
  and retains only the new mover bytes, never the unused before
  bodies. Required replacement backing must still succeed before the baseline
  advances; a fault in unused old backing cannot refuse the silent sync.
- The baseline's scope, the config file in effect and its rules, moves with its
  leaves, primed, told or silent: it is the scope the memo holds with the leaves
  it folds (for a follow step, the journal's), never read from disk for the
  step. An observation whose root is the baseline's own still brings its scope:
  a config that is no member can change the rules and no leaf. An edit of the
  config still on disk alone is claimed by no earlier frame, and the frame that
  tells it carries its `rescope` (`wire-contract.md` § A.9).
- A commit that moves the scope is told with its `rescope` on its own frame: the
  overlay journal keeps the scope at the mark and the members the new rules
  dropped (`DomainCache::overlay_rescope`), and the door's sink stamps the frame
  before it is recorded. The files the rules admit are unread then. The baseline
  keeps each scope a step replaced, told or silent, until the detector or a silent
  baseline sync has taken in a full observation made after that step (a door's
  settle step does not end it); an added path one of those scopes excludes
  is counted as `attested`, any other is a birth.
- A mover whose re-read digest disagrees with the observed leaf is a mid-cycle
  race: the cycle emits nothing and holds its baseline; the racing write's event
  re-fires detection. A write door does not wait for it: the change takes its
  place, and that mover is told without rev or nodes.
- The frame's `root_after` is the memo's root — what the read plane stamps, so
  push and read planes cannot disagree.
- Priming (the subscribe-time baseline) takes its members before the flock,
  unlocked: every member's bytes with its leaf digest and §6.4 backing handle.
  Under the flock, after the
  observation, the baseline is built from the memo's leaf view: a member whose
  snapshot digest equals its leaf keeps the snapshot's bytes, any other member
  is re-read and verified against its leaf, and a snapshot member the memo
  lacks is dropped. The baseline root is the observed root.
- Priming's member source is the workspace's resident generation (§6.8), the
  drawer: each member's version as the generation holds it, identified by the
  digest of those bytes, with no member read from disk. Under a host the
  baseline entry is the generation slot's own controller member; without one
  it shares the document's raw allocation. A resident generation is first
  brought current by the incremental pass a read makes (§6.8), before the
  flock. Disk reads under the flock are then the movers alone — the members
  whose leaf moved past the generation since that pass, and the members
  the generation serves no document for (§3 degradation). At the daemon wire
  door (`Op::Sub`), an unprimed subscribe enters the §3.2 cold gate first:
  while no generation is resident, one background drawer rebuild warms from
  the §6.5 checkpoint and §6.9 parsed snapshot while `sub` refuses retryable
  `corpus_warming` instead of piling up on the cycle gate or running a
  concurrent full-corpus disk snapshot alongside the drawer rebuild; once
  the drawer lands, `sub` primes from its resident generation. The byte
  snapshot below remains the fallback for direct in-process `WorkspaceRing::prime`
  callers with no resident generation, when that pass fails, or when the
  generation's bodies are not the watcher's provider's.
  The byte snapshot is one streamed, budgeted read of the hash domain.
  Under a host retention provider the snapshot reads, digests and retains one
  member at a time and releases its bytes before reading the next, so it never
  holds the corpus's raw bytes; the full snapshot a racing re-read falls back
  to is taken the same way. Without a provider both are the eager parallel
  read.
  The snapshot prepares the baseline map and any host retention outside the
  flock and ring-state lock. An unchanged snapshot is adopted by moving that
  prepared map; only mismatching/new members require replacement preparation
  under the flock. Snapshot retention is tied to the watcher's provider; a
  snapshot made for another provider must be rebound from verified selected
  bytes before adoption. This compatibility route may do additional work under
  the flock, so the workspace driver captures with its configured provider.
  The unchanged fast path requires equal membership length and equal keys and
  digests. Its tests isolate a content-only rewrite and a last-key membership
  change between capture and lock, then check the rows subsequently emitted.
  CI runs the default priming example with a deterministic allocation limit for
  unchanged and one-mover captures; it does not gate noisy wall-clock timings.
- Priming waits for the flock, holding its snapshot, for at most
  `PRIME_FLOCK_BUDGET` (3 s: with the 2 s door cookie budget it leaves half of
  a client's 10 s deadline for the snapshot and the observation). Ordinary and
  backstop cycles keep the non-blocking publication try on `.meridian/write.lock`
  (aside from the bounded late-hole wait during `drain_counted` when an unfed
  hole awaits a concurrent writer): a subscriber thread never blocks on an
  unrelated writer in steady state, nor does it run `WorkspaceRing::detect`
  synchronously on its socket delivery loop. Two per-ring background workers
  run while the ring has live subscribers, leaving each `push_loop` dedicated
  to draining `frames_for`, checking peer liveness and idle deadlines, and
  flushing frames to the socket:
  - `mrd-detect` drives ordinary non-floor detection (`detect_ordinary_unless`,
    every `DETECT_CADENCE`), so on an ordered, vouched feed outside edits
    applied to the resident memo are staged and published without waiting for a
    `DETECT_FLOOR_CADENCE` backstop walk or unlocked floor sweep (while an
    unvouched or unordered feed falls through to `mrd-backstop`'s floor pass).
  - `mrd-backstop` drives the `DETECT_FLOOR_CADENCE` (30 s) floor pass
    (`run_floor_pass_unless`, paced by `WalkPace` / `next_walk_at` at <= 50%
    duty cycle and independent of `last_detect`), holding `Succession::background_pass()` for the
    pass so handover preparation drains active walks before `flush_detect` and
    `grant: true`. It runs `Registry::backstop` (`fs::backstop_movers`) and
    `Registry::door_observation` off `cycle_gate`, then joins `cycle_gate`'s
    fair FIFO queue for the post-observation reconcile (shared with
    `cycle_inner`) and monotonic floor-clock anchoring. Unanchored or errored
    retries back off exponentially with jitter up to `DETECT_FLOOR_CADENCE`,
    and a `RingReplaced` outcome exits `mrd-backstop` immediately.
  Both workers install a per-pass `fs::caller::watch_flag` around each pass
  against daemon shutdown, handover `quiescing()`/`handed()` (and `granting()`
  on `mrd-backstop`), and `!has_subscribers()` (so an abandoned handover never
  latches `Gone::Stopping` across `resume_all`, unlocked `backstop_movers`
  walks abort promptly between directories/files without touching `feed` or
  `.meridian/cookies`, and unsubscribed workers exit without acquiring
  `.meridian/write.lock`), exit when `has_subscribers()` drops to zero, and are
  drained boundedly by daemon teardown. A flock still held at the budget
  refuses the `sub` `workspace_busy` and leaves the watch unprimed; the
  engine never acks a root it did not observe under the flock, and folds no
  corpus under the ring's state lock, which every writer's ring advance takes.
- The unlocked snapshot's own root is written nowhere — not the baseline, not
  a frame, not the ring. Taken unlocked, it can fold a batch mid-landing, a
  root no door committed; only its bytes are reused, each one verified. The
  generation's stamp is likewise unused: its members are candidates, each
  checked against the flock-held leaf. A
  re-read that disagrees with its leaf falls back to the full byte snapshot
  under the flock.
- The ring holds no private fold memo, and a plain mutex keeps the
  single-flight gate. A poisoned gate is recovered like the ring-state mutex:
  poison records a previous unwind, not a currently running cycle. An unwind
  after publication cannot permanently disable later detection or lose the
  already recorded frame.
- Non-UTF-8-**named** members stay baseline-invisible as the snapshot kept
  them (their leaves still fold; a `wire::Path` cannot spell them); non-UTF-8
  **content** classifies normally.

**What does not change.** The floor pass — walk semantics, §6.2 trust close,
refusal shapes — is untouched. `Reused` keeps its zero-parse proof; a rebuild is
still `fs::update_corpus` against the memo's leaf set. Run-plane bracket
observations (guard grade, locked-window law) keep their live floors.

**What a floor pass costs.** A pass is the domain walk (one `stat` per
directory, the listing from memory where the directory is unmoved), one
identity per member, and one ordered compare of those identities against the
leaf memo. A member whose record the §6.2 close still trusts is left as it
stands: no memo entry is rewritten and no tree node is visited. Only the
difference is acted on: a mover is read and set, a remembered member the walk
no longer lists is removed. So a pass that finds nothing moved costs the sweep
and the compare, and every further cost follows what moved. The name-keyed
rows a guard bracket compares are built from the memo only for the callers
that take them; the root is the tree's fold and needs none.

Member identities are the `lstat` key (device, inode, size, mtime, ctime). On
macOS a worker takes a directory's members together, in one
`getattrlistbulk` conversation per directory, and the keys are field for
field the ones `lstat` reports; a member the listing does not answer (gone
since the walk, no longer a regular file, the directory unreadable) is
statted by path, so every refusal reads as it did. One `lstat` per member
resolves the whole path each time and the calls contend in the kernel.
Measured on an M1 Max, 221,873 members in 2,222 directories, one sweep of
identities alone: `lstat` 461 ms on one thread and 157 ms on eight;
`getattrlistbulk` 244 ms on one thread, 96 ms on four, 109 ms on eight, which
is why that sweep fans out to four. A whole quiet pass there
(`DomainCache::root`, `crates/fs/examples/domain_cost.rs`): about 140 ms.

### 6.8 The absorb path — deriving the answer at the cost of the change

**Motive, measured.** On 37.8k members over 15 s at 2 foreign writes/s:
~0.25 CPU-s per absorbed change, ~26.6 CPU-s per 60 s — two flat rebuilds
(overlay fold, rebuild tail fold) plus carried-document clones.

> **The law.** The resident tree is the serving instrument. The served workspace
> root derives from the one memo's incrementally maintained fold (§6.1) — never
> from a second tree rebuilt over the leaf set the memo already carries. An
> incremental pass carries an unmoved member's document slot by shared
> reference, never by copying or hydrating its body, and folds nothing when
> its built leaf set is byte-equal to its snapshot's — its stamp is then the snapshot's own root,
> taken with the snapshot under one lock. On the serve path the flat build
> over a leaf set survives in exactly three roles: the cold observation
> (no resident state yet), the divergence tail of an incremental pass (a mover
> vanished or changed since the snapshot, so the pass folds what it built),
> and the equivalence gate's oracle. Run-plane bracket observations stay out of
> scope (§6.7).

Gates:

- **§4.2.1 purity is the equivalence.** The canonical trie shape is a pure
  function of the entry set, so the maintained fold and a fresh build over the
  same leaves cannot differ; the property gate (op history vs fresh build, §4.4
  collision keys included) proves it.
- **Lockstep, gated at the memo grain.** Leaf memo and resident tree advance in
  one guarded act at every mutation site: the observation generation, the
  own-write overlay (leaf, remove, membership), the §6.5 restore (which checks
  the rebuilt tree against the stored `tree-root` before adopting a row). The
  absorb-path gate asserts served fold == flat oracle per mutation class.
- **One instrument, one truth.** The floor pass keeps its §6.2 walk, stat and
  read semantics; its fold is the resident fold.
- **The §6.3 audit edge is untouched.** Stamps stay on the guarded write path;
  only the source of the served value moves.
- **The stamp law holds** (§6.7): the resident fold is the fold of the memo's
  content digests, and the fold-free rebuild stamp rides input-equality — by
  purity, byte-equal inputs fold to the same value.
- **Sharing changes ownership, never content.** A parsed document is immutable
  once built (`model` law: derived, disposable): a shared reference changes who
  frees it, and a rebuild allocates movers only.

The fold counter keeps its semantics — zero on a quiet vouched pass, one per
advance, counting served-fold recomputes — and now runs O(dirty vertices),
never O(corpus).

**The incremental pass takes movers, never the leaf set.** Motive, measured:
on a 72.5k-member sessions root a pass that received the memo's whole leaf
set searched every member in two maps and rebuilt the leaf map, the docs map
and the name index for every change, on the 1 s prewarm and again on every
reader holding a stale stamp — 40–110 % daemon CPU at under one change a
second. On a 325k-member sessions root, walking both leaf maps under
`Mutex<DomainCache>` still held the mutex for ~150 ms per build, while
`backstop_snapshot`, `prepare_root_sweep`, `checkpoint::prepare`,
`leaf_digests`, and `heap_bytes` held the mutex for 180–775 ms each.

> **The law.** `DomainCache` keeps its leaf and directory maps in persistent
> copy-on-write trees (`O(1)` snapshot clone, `O(1)` incremental heap-bytes
> accounting) and maintains a bounded monotonic leaf-change journal keyed by
> each served `MerkleRoot`. For an incremental pass whose prior generation's
> exact `at_fingerprint` stands inside the retained journal window, the memo
> derives the movers in `O(movers log corpus)` under the memo lock — returning
> the exact same sorted `Vec<LeafMove>` as a full ordered merge. When the prior
> root is absent (cold start, a diverged build whose own fold differs from any
> served memo root, a restored parse-cache snapshot, a re-baselined memo, or a
> history window overflow), the memo returns an `O(1)` persistent snapshot of
> its leaves and releases the mutex so the full ordered merge (`leaf_delta`)
> runs completely off the lock. On the backstop cadence, an off-lock full
> `leaf_delta` audit compares the resident engine against the memo and loudly
> evicts the resident engine on any mismatch. Likewise, `backstop_snapshot`,
> `prepare_root_sweep`, `checkpoint::prepare`, and `DomainCache::heap_bytes`
> take `O(1)` snapshots or tracked counts under the mutex and run
> serialization, watermark probes, and disk walks outside the lock. The pass
> starts from the prior build's maps and applies the movers alone; reads,
> parses and name-index work are O(movers). The name index is the prior build's
> own, shared by reference, until a mover adds, removes or re-aliases a
> document; then that mover's rows move to the positions a from-scratch build
> over the final docs map gives them. A prior with no index (the §6.9 restore)
> builds it from the final docs.

The eager document map, resident slots, leaf digests and both name tables
are ordered, copy-on-write trees. A generation shares the root until its
first edit. Each edit copies only shared pages on the search path and
neighbours touched by rebalancing. A page holds at most 64 rows or child
references. A single candidate lives in its row. A multi-path list stays
shared until that bucket changes. When a document changes aliases, only
its added and removed alias keys need edits. Readers keep the prior root,
including its key order and old candidate lists.
Releasing a superseded generation frees only pages and members with no
remaining owner. The host census (§6.4) visits each shared page once,
including the capacity of its row or child vector and the owned keys.
The separate map of unserved members (non-UTF-8 contents) is copied in
full when the pass starts.

Collecting a sorted stream of digests builds leaf pages in order, then
packs their parents from the bottom up. Each level distributes its final
short page across the last two siblings so future edits see the same
occupancy bounds as incremental builds. Collection takes linear work on
the memo's ordered input. Equal keys retain the first key and last value.

The one-member measurement (`crates/fs/tests/warm_generation.rs`) starts with
325,609 members and a prepared mover and root. It measures the incremental
pass and release separately, for a content edit and a change of alias.
The memo's search for movers and the host's heap census are outside this
measurement.

**Readers that miss at one fold share one pass.** Each reader takes its own
currency fold. Of the readers of one workspace that took the same fold and
found the resident generation at another, the first to arrive takes the
rebuild (`Registry::warm_generation`) and the others wait for it, holding no
lock. Each of them — the first once it holds the rebuild, a waiter once the
pass it waited for has ended — serves the resident generation when its stamp
is the fold that reader took: the generation a warm hit at that fold serves,
with zero parses counted to the reader. Otherwise the first runs the pass.
The waiters are released when the generation is published, before the
host's census runs. A waiter waits for the one pass that was running when it
arrived, never for a later pass at the same fold.

A waiter that finds no generation at its fold (the pass failed, or another
rebuild moved the resident generation first) takes a new currency fold. At a
fold it has not waited at, it joins that fold's readers as above. At a fold
it has waited at, it runs its own pass without waiting: a reader waits at
one fold once per call, so the waiters of a failing pass then fail
concurrently, each on its own error.
Readers at different folds run their passes concurrently; publication is
decided by comparing the resident stamp with the one each pass started from,
so an older build never replaces a newer generation.

The prior must describe every UTF-8-named leaf with either a document slot
(hot or cold) or an unserved condition. A cold slot is not a hole and does
not become a mover on each prewarm. Builders publish a leaf together with
its slot or condition. A prior whose membership disagrees pays one scan for
real holes and reconciles them as movers.

The eager pass (`fs::update_corpus`) loads 16 or more movers on two to four
workers: each mover is read, checked against its planned leaf and parsed off
the caller's thread, and every mover is loaded before the first is applied.
The pass then applies them in mover order, so the maps, the name index, the
divergence verdict and the refusal (the first failing mover in mover order)
are the ones the one-at-a-time pass produces. Fewer movers load one at a
time.

Under the residency controller the same pass runs over a generation's slots
(`fs::update_corpus_with` over `registry::residency::catalog::Slots`). An
unmoved member keeps its slot by shared reference, so consecutive
generations hold one controller member for it, and the pass hydrates
nothing. A mover is read, checked against its planned leaf, parsed, entered
into the name index and published as a cold slot over retained backing; its
tree is dropped at publication, before the next mover is read. A slot
records the aliases its document was indexed under, and the rows of a
replaced or removed version are removed by those aliases, so a rebuild never
pins an old version. A cold build is this pass over the empty generation
with every leaf a mover: it holds one member's bytes and tree at a time,
never the whole corpus.

**The engine's bodies.** A served engine generation holds its bodies in one
of two forms, fixed for the life of its registry. Without a residency host
the generation owns an eager document map and its leases borrow, so they
cannot fault. With a host (`registry::residency::Host`: the shared
controller and the raw store, carried by
`registry::Config::residency`) the generation is a
`residency::catalog::Catalog` over slots: `Registry::warm_or_build` runs the
pass above over the resident generation's slots, or over the empty
generation when none is resident, and publishes its product. Every serving
door (read, links, decorations, walk, sql, run, script) reads the engine
through `DocumentCatalog` and `LockFacts`, so both forms answer the same
bytes, and under a host a known member whose backing cannot be read is that
door's member fault, never a read of the workspace file. A host-built
generation takes part in the §6.9 parsed snapshot through its slots: a cold
start adopts the snapshot's verified records into cold slots, the prior of
the pass above, and a save streams the generation's members, one retained body
at a time (§6.9, Restore under a host and Saving under a host).
`Registry::reap_to_budget` does not estimate a host-built generation from raw
bytes: its bodies are the controller's, which sheds them to its own limit as
their pins release, and its metadata is in the host floor, which the sweep
evicts whole workspaces to meet (§6.4, the reaper under a host). `mrd daemon`
installs a host of `MRD_RESIDENCY_HOST_BYTES`, of min(physical memory,
16 GiB) when the variable is unset, and none under `0` or unset where physical memory cannot
be read (§6.4).

**Cold access and consumers.** `Document` remains immutable and pure;
`model` owns membership/access contracts, not I/O or a registry. Replace the
assumption that `Docs` is a map of permanently resident `Arc<Document>` with
complete member descriptors and explicit, fallible access to a pinned
document. The registry owns the shared residency controller and supplies a
loader through that contract; `fs` owns source read, digest verification and
parsing. In-memory fixtures have an eager implementation of the same
contract. No infallible map indexing, iterator that omits cold members, or
fallback empty document is a legal cold access.

The first SQL consumer uses `model::catalog::DocumentCatalog`: immutable,
complete path/revision metadata, a name index, and a fallible document lease.
Membership and rooted name resolution never require target bodies. The eager
adapter borrows existing documents and builds its index only on demand.
`registry::residency::catalog::Catalog` captures an already-built generation
into required backing and controller members; it retains no eager document
owners. Capture is not the final streaming builder or daemon activation: its
metadata/backing floor and capture staging still belong to its host.

`SqlStore::sync_catalog` compares metadata, then scans pinned bodies through
the existing bounded row batches. A lease ends after its document has been
projected, before the next pin or SQL batch flush. A known member that cannot
be pinned, or whose parsed revision disagrees with its descriptor, is an
explicit fault; it cannot disappear from SQL. In a same-domain append, a
fault after any batch has flushed rolls back the entire generation, including
bodies, tombstones and pin. A fingerprint-domain change retains the existing
delete-and-rebuild policy. The unchanged fast path does not hydrate bodies; when no rooted row needs
re-resolution, it does not build the eager index either. The existing `sync` entry uses the eager adapter.

The daemon's `sql` arm hands `sync_catalog` its selected engine generation as
that catalog: membership, revisions and the generation's own name index come
from the engine, and each projected body is a scan pin. Which mounted roots a
statement needs is `DocumentCatalog::link_roots`, the union of the members'
link-addressed mount names, so choosing them pins nothing. A generation that
owns its documents holds that union as a count of members per root, made once
at a whole-corpus build and carried by an incremental pass, which recounts
only the members whose document it replaced, added or dropped; answering it
walks no document. A mounted root is
bound into `model::catalog::RootedCatalog` as its resident engine's catalog
(`wire_serve::mount_corpus::ServedCorpus::catalog`): rooted name resolution
reads that root's membership and name index and never a document of it. A
mounted root's eager document map (`ServedCorpus::docs`) exists only where
its generation owns one; the eager lanes' `MountCorpora::rooted` is its only
reader.

The pin plane's wire door (`walk`) reads the same generation catalog through
`view::walk::walk_leased`. Which mounted roots a walk needs and which members
can declare an edge are the generation's lock facts (`view::walk::LockFacts`,
the per-member facts of §6.4), so neither question pins a body unless a page
carries a lock row. For an `up` walk, the walk follows only the pages reachable
from the walked root — querying per-page lock presence and mounted roots via
`LockFacts::page_lock_roots` in O(log N) without scanning the corpus — so
unreachable lock holders and mounted roots they alone address are never read or
warmed; a `down` walk needs reverse edges across dependents, so it reads
`LockFacts::lock_roots` and `LockFacts::lock_holders`. In both directions, the
walk scan-pins each visited lock holder to read its mounts and pins, releasing
it before the next, then scan-pins an edge's target only while that one edge is
classified: a walk holds at most one body at a time, and a member that carries
no lock row and is no edge's target is never read.
Membership, name resolution and the rev citations come from metadata. A
mounted root's target is leased from that root's catalog; the ambient hash
domain and disk questions travel with `model::catalog::RootedCatalog`. A
named page outside the hash domain is admitted as one more member whose
document the call holds, entered into a copy of the generation's name index.
A member the generation knows and cannot pin, or whose parsed revision
disagrees with its descriptor, is an `io_error` naming that member (a mounted
root's as `root:path`): never a grey or red row and never a missing edge.

The `remove` door (wire § A.3) uses the same resident generation outside
`.meridian/write.lock` so a removal never reads or parses the full corpus while
holding the workspace write flock. Each residency `Slot` carries an inline
128-bit ambient referrer Bloom filter (`model::catalog::LinkBloom`, zero heap
allocations) populated once at `Slot::publish` via `query::ambient_referrer_bloom`
from every ambient body wikilink/embed, keyed frontmatter wikilink, and ambient
`meridian-lock` pin target's normalized key and basename; only slots matching
the target's basename or aliases are scan-pinned to compute exact inbound
referrers, which are then verified against a vouched `root_before` under
`.meridian/write.lock`.
The eager lanes (`mrd walk`, `check`, `status`) run the same walk and the
same colour computer over a document map, whose lends cannot fault.

SQL scan pins do not promote read recency. Tests observe lease release from
inside the batch flush and hold that recency contract by the eviction order
of hot members, not merely by their eventual cold state.
These catalogs consume one immutable generation. They do not read the watcher
memo's root and leaves separately; making that observation atomic remains a
watcher activation requirement.

Named serving reads acquire their body through
`wire_serve::read::with_document`. A catalog member uses an interactive
`DocumentCatalog::pin_read` lease, verifies the parsed revision, and computes
its answer before that lease ends. A known member's backing failure or absent
lease is an I/O fault, never permission to load a newer workspace file.
An explicitly unserved member keeps its `invalid_utf8` refusal; a true
nonmember keeps the existing named live-source read contract. The callback
cannot return a borrowed document. SQL continues to use scan pins, while the
controller's interactive pins promote read recency.

Warm serving callbacks hold an `Arc` to their selected engine generation,
with the registry engine-map lock released before body access. A concurrent
rebuild can publish a replacement without changing that callback's generation.
The warm-to-snapshot reap race still returns the existing retry refusal.
The daemon's named read adapter remains eager until activation; this seam does
not migrate engine publication by itself.

Run and script entry worlds read the generation their attempt pinned through
the same interactive lease (`model::catalog::read`). A `run` mode row leases its
page only to copy out what the row runs (below); a `script` read holds the entry document's
lease for one builtin, and an armed overlay is built under it and kept by the
attempt, not by the lease. Entry-rev threading leases each armed target once.
The commit's touch-set premises are the entry generation's leaf digests, read
from metadata, so a premise never pins a body. Glob expansion enumerates
membership from metadata. A member the entry generation knows and cannot
lease faults where it was asked for: that one `run` row is refused while its
siblings answer for themselves, a `script` read is a read fault of that
attempt, and a threading fault refuses the commit before anything is issued.
None of them replays an earlier effect, loads the workspace file in the
member's place, or moves the attempt to a newer generation.

A transient fault leaves a serving door as a `retry` refusal —
`workspace_busy` on a frame, the same class on a `run` row and in a `script`
read fault — where every other member fault is `io_error`. The named-read and
scan doors name the member; the SQL arm's refusal carries the admission's
words alone. The SQL arm rolls back the whole append on either: a same-domain
append keeps the previous generation, and the fingerprint-domain arm, which
recreates the cache before it appends, is left empty and unpinned. The retry
appends again. The seam's bounded retry covers the retirement and failed-wave
races. Occupied allowance is returned at once. When the request's own leases
alone keep the member out (§6.4; a composed read holds its page while each
lock target is coloured), it leaves as `io_error` naming the member and the
allowance, never as `retry`.

A `run` mode row copies out of the lease only what the row runs: the page's
file rev, its `caps:`, and each anchor's block (its rev, language, source and
task binding, or the reason it is not a block). It releases the lease before
the block executes, so no body of the generation is pinned while a hook's
Starlark and `bash()` run, and a request that hook sends back into the daemon
meets no lease of the row. The copy holds one resolution per anchor on the
page: a fence's bytes, or the anchor's name and why it is not a block. Never
the parse tree. It is gathered from one walk of the tree, so a fire costs one
walk of its page however many anchors the page carries. Under a residency host
the copy is charged to the controller as its own floor
(`run::modes::Page::heap_bytes`) from the copy until the row ends.

The link plane and a composed read's claim-link colours scan through the same
catalog. `query::links_in` enumerates membership from metadata and pins one
member at a time with a scan pin (`model::catalog::scan`): its edges are
computed and the lease released before the next member is admitted, so a
whole-corpus edge map holds one body, and a named page pins that page alone.
`wire_serve::read::links` decides member, unserved and nonmember from
metadata; `wire_serve::read::page_decorations_in` reuses the page the read
already holds and scan-pins a lock target only while it classifies a pin
that one of the page's links addresses. Scan pins do not promote read recency. A member the catalog knows
and cannot pin, or whose parsed revision disagrees with its descriptor, is an
`io_error` naming that member: it is never an absent edge-map entry, an
undecorated pin or a `gone` colour. Only a path the catalog does not hold is
absent.

The dependency-neutral byte contract is `model::bytes::ByteSource`: a
retained version has a fixed digest and length, and reading it returns shared
immutable bytes or an explicit error. `SharedBytes` preserves arbitrary bytes;
its UTF-8 form and `Document.raw` share the same `Arc<String>` allocation.
Constructing either form from owned bytes preserves the payload allocation,
and cloning a document does not duplicate its raw body. No mutable byte view
is exposed by the byte contract. `fs::hydration::document` checks the returned
length and digest against that retained identity before parsing, then reuses
the UTF-8 allocation through the same model builder as an eager read. It has
no workspace-path argument or fallback to a newer file. Required backing
errors and invalid UTF-8 remain errors; empty valid bytes remain a document.
`HydrationError` distinguishes source faults, identity mismatch and invalid
UTF-8 so corrupted backing cannot be classified as a non-UTF-8 member.
This byte contract does not itself provide single-flight loading, body pins
or budget enforcement: those belong to the residency controller below.

The concrete slot states are cold (descriptor plus retained verified backing
handle), loading (that handle plus one loader with budget reservation), and
hot (shared raw bytes plus a parsed document and its byte charge). An
operation's returned pin owns the hot version while it uses it. Eviction
changes hot to cold only when no operation pin exists. Failed hydration releases its reservation and
leaves the descriptor cold; it never removes membership. Share an immutable
raw byte buffer between the document's UTF-8 view and watcher instead of
copying it into a second `Vec<u8>`. Invalid UTF-8 has the same byte identity
and backing obligation but no parsed document.

`registry::residency::Resident` supplies the per-version lifecycle primitive.
Every loading wave has one completion shared by its waiters, including source
failure or an unwinding loader; a later retry cannot replace that wave's
outcome. A returned body pin retains both body and version descriptor. A read
invalidates earlier eviction tickets; a scan does not heat recency, but its
live pin still prevents shedding. Tickets are specific to one slot and load
revision, and shedding rechecks pins under the slot lock before dropping the
body outside it. Escaped shared raw views remain visible through a weak owner
and can be reused on rehydration without allocating a duplicate payload.
The primitive's raw/tree census is per slot, not a global budget: admission
reservations, global recency, backing/flight/container accounting, orphan raw
ownership after descriptor destruction and serving migration still belong to
the controller integration and are required before daemon activation.

Locking preserves the existing workspace write flock and memo-before-ring
order. A slot/accounting lock covers state transitions and counters only;
release it before disk I/O, parse, spill compaction, or waiting for a loader.
An eviction takes a candidate's versioned handle, prepares any required
backing outside those locks, and rechecks its identity and pin count before
dropping the body. A concurrent touch or replacement loses that eviction
attempt, not the document. No registry-map lock spans a corpus walk or save.

For an existing serving slot, hydrate the requested version from its hot raw
body or retained §6.4 backing handle and verify its identity before parsing.
Current source is an alternate recovery source only if its bytes match that
version's leaf digest; it is never the only copy permitting a live slot to
become cold. Once verified, the same parser and node-rev law produce the same
spans and revs as eager residency. The loader returns a version or a fault;
it cannot choose a newer generation on behalf of its caller.

**Entry semantics govern retries.** The operation's existing contract decides
when its generation is selected and whether it may advance:

- A fresh observation/build may reconcile a source mismatch and retry before
  publishing its generation or an answer, at an entry boundary that already
  permits a currency pass. This is not a general retry license for a cold
  member in a previously selected world.
- `fire` and pure script hash-domain reads retain the generation selected by
  their existing entry contracts (`run-plane.md` § The world a mode-bearing
  row runs against; § The script entry). Shedding adds no currency pass or
  memo borrow to a fire-only entry. The existing `load` freshen stays at its
  entry boundary; a later cold access does not repeat it. A pure script's
  entry descriptors keep their version handles through watcher advancement
  and engine replacement. Its own-write overlay and entry-rev threading keep
  their existing semantics, and commit still checks the live touched
  premises. Out-of-domain script reads and effects-mode live reads retain
  their existing live-source contracts.

A cold miss cannot restart a bound entry onto a newer world, even before that
entry has produced an effect. No whole side-effecting submission may be
replayed to resolve a later cold miss after an earlier run target, callback,
effect, response or commit has occurred. Hydration may retry the same member
version within the existing deadline. If that version cannot be recovered,
return the existing per-target/attempt fault or partial-result behavior,
preserving earlier outcomes; never re-execute them. Guarded writes retain
their disk-truth checks under the flock: historical read bytes supply the
entry premise, not authority to overwrite a changed live node.

All body consumers must take the explicit access path. The implementation
boundary includes:

| Consumer | Required access behavior |
|---|---|
| `crates/model/src/{lib,selector,walk}.rs`, `crates/query/src/lib.rs`, `crates/wire-serve/src/read.rs` | Resolve membership/name candidates without loading all bodies; pin the selected document while computing its answer. |
| `crates/wire-serve/src/mount_corpus.rs`, `crates/registry/src/{engine,walk_op}.rs` | Mounted roots use the same controller and global budget; holding an engine generation pins descriptors, not every body. |
| `crates/registry/src/run_op.rs`, `crates/run/src/` | Retain the mode entry's generation and byte handles; cold `fire` serves that version without a new currency pass. Preserve the existing `load` entry freshen and per-target results; never replay earlier targets to resolve a later cold miss. |
| `crates/registry/src/script_op.rs` | Pure hash-domain reads retain entry-version handles across rebuilds and watcher advances; own-write overlays and live commit guards remain intact. Keep the existing out-of-domain and effects-mode live-read boundaries. |
| `crates/query/src/relocate.rs`, `crates/wire-serve/src/{relocate,remove,middleware}.rs`, `crates/check/src/`, `crates/mrd/src/{check_cmd,check_armed,repair_cmd,status_cmd,walk_cmd}.rs` | Referrer, link, check and policy scans enumerate every member and stream pinned documents; cold residency never means absence. Preserve the existing atomic write-plan/guard rules. |
| `crates/view/src/{facts,lib,read_face,store,walk}.rs`, `crates/registry/src/{sql_op,mw_sql}.rs`, `crates/mrd/src/sql.rs` | Build or refresh SQL from a bounded stream over complete membership, retaining atomic generation publication/rollback; a cache shed is not a deletion from SQL. Existing SQL memory settings are independent. |
| `crates/fs/src/lib.rs`, `crates/registry/src/{registry,parsed_cache}.rs`, `crates/parse-cache/src/snapshot.rs` | Cold build, incremental movers and snapshot save/restore stream through the same slots without accumulating a second eager corpus; bulk cold/mover passes and snapshot adoption may run across a bounded worker pool where each worker publishes its slot and drops the parsed tree before claiming the next member, preserving deterministic lowest-index error semantics and exact `CorpusIndex` parity. |
| `crates/policy/src/`, `crates/wire-serve/src/watch.rs` | Rule/reaction inputs use explicit pins and retain before/after identity; subscription classification uses the backed baseline of §6.4. |

An operation that needs a multi-file write plan may retain its plan, but
cannot retain every scanned parse tree as an accidental consequence. The
plan's payload and concurrent operations are charged transient work. Rebuilds
share slots for unchanged versions across generations and replace only
movers; releasing an obsolete generation cannot resurrect shed bodies.

### 6.9 Durable document reuse

A process restart or resident-budget eviction loses ownership of parsed
documents, not their content identity. The engine may persist a disposable,
per-workspace document cache outside the hash domain. Markdown remains the
sole authority. Optional cache absence, contention, incompatibility,
corruption, or a failed save changes reuse cost only; none can make an
otherwise available workspace fail or serve different bytes. A record
explicitly retained as required historical backing instead follows §6.4's
retention and data-fault contract, independently of optional cache lookups.

**Three independent objects.** The §6.5 observation checkpoint establishes
file identities and leaf digests under the normal pre-serve barrier. The
document cache maps a content digest to the immutable document derived from
those bytes (or its invalid-UTF-8 condition). The SQL projection is a separate
consumer. None is reconstructed from another plane's lossy projection.

**Compatibility.** The document format and semantic parser generation are
independent of the daemon build SHA, package release number, and SQL schema
salt. The semantic generation is derived at build time from the parser,
governed-model, address, and codec sources and their locked dependency set.
A changed input conservatively invalidates parse reuse; the covered crates'
full Rust sources and manifests are hashed, so even a comment or other
metadata-only edit in those inputs may invalidate reuse. An unrelated daemon
implementation change does not. The cache uses a separate `parsed-v1`
drawer under the existing workspace bucket, with the same registration,
locking, last-use, clean, and GC rules as other drawers.

**Restore.** First establish current membership and digests through the
existing currency instrument. Then decode only cache entries whose digest
is wanted by that current leaf set. Check the format/generation, record
checksum, raw-content digest, UTF-8/span bounds, tree depth, and node revs.
Malformed records are misses. A broken framing boundary ends adoption at
that boundary; already verified records remain usable. Bound all allocations
by the available record bytes and a cache-entry size ceiling. Large documents
that cannot be cached still parse and serve normally. A record stores no
`hpath`: it is a function of the tree's section headings, recomputed after
decode by the same assignment the parser runs, so a record's size and its
decode stay linear in the document.

Each record's checksum includes the semantic generation, type, content digest,
and payload, so a verified prefix cannot adopt an old-generation record under
a different header. The generation and checksum bind the derived representation produced by this
engine; the cache is private local derived data, not an authenticated remote
input. Restoring does not re-run the parser to prove every semantic field.

Map verified objects onto current paths, including renamed or duplicate
content, and pass this transient prior through the SAME `fs::update_corpus`
used by resident rebuilds. Adoption obeys the shared residency budget: decode
one record, derive its name/alias rows, publish its slot, then release the
temporary pin. Do not retain a second decoded corpus. Only misses and movers
read/parse source. Rebuild the corpus name index from verified documents;
never deserialize an index or persist an epoch cursor as authority.
The install guard controls publication: the witness (the resident is still
the engine the rebuild judged against) and the observation order (no
currency pass newer than the rebuild's own built or found current the
resident), so an older concurrent build cannot replace a newer engine, and
a rebuild parked across a revert (v1 → v2 → v1) cannot replace the v1 a
later pass validated. `WarmOutcome::Built.docs` continues to
count actual parses, including zero when a cold engine restores completely.

**Restore under a host.** With a residency host (§6.8, the engine's bodies)
the adoption streams bounded batches from `corpus.v1` across a bounded worker
pool: the reader verifies the header and stream framing while workers verify
record checksums, decode each wanted record, publish it as a cold slot over
retained backing, and drop the decoded tree before claiming the next record,
keeping transient payload and parse-tree memory bounded to the in-flight batch
and worker count rather than the corpus size. First-valid-record-per-digest
order is preserved, and the name index is built in one sorted pass over the
adopted slots' paths and aliases to match a from-scratch build identically.
The adopted slots, conditions, leaves and index are the prior of the §6.8 pass
over slots, so the pass reads and parses exactly the leaves no record covered.
A slot that cannot be published ends the adoption, and the build is the pass
over the empty generation.

**Storage and saving.** A streaming, checksummed snapshot keeps restore to
one sequential file instead of one file per document. Entries are keyed by
content digest and deduplicated within the workspace. Temporary writes are
atomically replaced; a torn temporary file is never a restore candidate.
Encode one document at a time so the snapshot size is not also a transient
RAM allocation. A first completed cold build, eviction, and graceful shutdown
are save opportunities. Skip a snapshot already saved at the same engine
fingerprint. Do not periodically rewrite the whole parsed corpus for routine
edits. An older snapshot is useful: the verified leaf set selects its unchanged
members and ordinary incremental reconciliation absorbs later edits.

**Saving under a host.** A host-built generation holds no document map to
encode from, and its save hydrates only what the snapshot it replaces lacks
(`parse_cache::snapshot::rewrite`). The save copies every document record of
that snapshot whose digest the generation's leaf set still names, checksum
verified and not decoded, then encodes each member no copied record covers
from its retained backing, verified and parsed outside the allowance as the
§6.8 pass parses a mover, one member at a time. The save takes no lease, so
it never occupies allowance a serving request needs and leaves no body
resident. A member whose backing cannot be read or verified is written as an
abstention and parses at the next restore. The save opportunities and the same-fingerprint skip are those
above.

The smaller observation checkpoint may be coalesced in the background, only
when dirty. Capture its journal cursor before its consistent memo snapshot;
encode and write after releasing the memo and registry map locks. Background
saves skip contended state. All cache writes are best effort and observable;
a failed save never prevents eviction or publication. Persistence I/O must
not run under a lock that a hook fire or corpus lookup needs.

Acceptance covers unchanged restart (zero parses), one mover, add/remove/
rename, duplicate content, invalid UTF-8, incompatible generations, corrupt
records, truncated saves, unavailable storage, concurrent publication, eviction,
and cache GC. A representative corpus measurement must publish encoded size,
encode/decode cost, and save memory behavior before relying on this format
for a large workspace.

**Reuse after a document shed.** The sequential snapshot remains the durable
restart format. A process may retain a lightweight digest-to-record-offset
index built while validating its framing; it must recheck generation,
checksum, digest and node invariants whenever decoding a selected record.
Reading one cold member must not decode the entire snapshot. An optional
lookup miss uses the slot's retained §6.4 backing; a fresh observation may
instead read verified source at its permitted entry boundary (§6.8).
Snapshot saves stream hot and cold members; a failed or skipped save never
requires hydrating all cold members before they may be shed. The §6.4
retention obligation covers serving generations as well as watcher baselines
and never depends on best-effort snapshot publication. A snapshot record
explicitly retained as required historical backing has that obligation's
lifetime and fault behavior; it is no longer merely an optional lookup.

**Residency acceptance.** Choose a fixture budget above its audited
non-sheddable floor and below its eager body cost. After operation pins
release, the subscribed corpus sheds to that measured bound without losing
its subscriber, cursor, next seq or node revs.
Exercise unchanged reads and guarded writes, SQL, links, check, walk and the
move/remove referrer scans against the same eager corpus. Edit/remove/rename
cold watcher members, including `HOOKS.md`, and verify before/after reactions
and frame continuity. Cover source races, invalid UTF-8, spill/cache faults,
oversized documents, concurrent hydration/pins, cold restart and repeated
single-member rebuilds. Run the release engine on a private real-root copy
with a live wire subscription and replayed changes for hours under an 8 GB
host shape, measuring RSS+swap below 4,000,000,000 bytes; add a second
subscribed copy under the same global budget. State the measured metadata
floor, retained-generation/pin/transient overage and SQL limit,
plus read/put/sub-delivery and cold-member latency against main. Record the
RSS kept after the SQL queries before and after a `malloc_trim` probe, on the
76,000-page corpus and on a 128 KiB long-heading page: a measurement of
allocator retention, not a gate. A short
allocator probe establishes component cost, not this soak-test acceptance.

Extend both existing generation-bound regressions with forced body/parse-tree
shedding and absent, stale or unusable optional snapshot backing:

- `crates/registry/src/run_op.rs`:
  `a_fire_runs_the_resident_corpus_and_a_load_freshens_it`. Include an
  unsubscribed root with no watcher baseline to retain bytes accidentally.
  Warm `HOOKS.md` A, shed it, then overwrite or delete its source. Fire must
  execute A with A's block rev and no added currency pass/memo borrow. In the
  overwrite case, load selects B and the next fire executes B with its rev.
- `crates/registry/src/script_op.rs`:
  `a_foreign_edit_after_entry_is_invisible_to_reads_and_refuses_the_commit`.
  Retain the entry generation, shed the member before its first read, make
  the foreign edit, advance the watcher and publish a newer engine. The
  earlier script still reads its entry bytes/revs and its live guard still
  refuses the moved premise without a write. Include an unsubscribed variant
  and overwritten/deleted source variants, so neither a current watcher nor
  current disk can hide a missing generation reference.

Also exercise a later cold-target fault after an earlier target has produced
an effect: the earlier effect occurs once and its result remains, with no
whole-submission replay. Check backing-record lifetime across snapshot
replacement/GC, last-generation release and spill compaction. These gates
test byte recoverability and operation semantics, not whole-corpus RAM pins.

## 7. Integrity surface + CAS — the grain ladder

One instrument serves every grain: the resident tree (§6). A **premise** is
what a guard claims — this scope still holds this token — and the engine
re-checks it before the write lands. Every addressable node is a legal
premise; each row below is one grain, with the refusal it gives. Coverage
sufficiency, field spellings and guard requiredness are wire-side law
(`wire-contract.md` §5.3–§5.4).
**No separate `guard` op** — integrity = mint + premise + `diff`.

| Premise / op | Grain | Question | Failure |
|---|---|---|---|
| `if_node_rev` (on `splice`) | one node | is this section still what I read? | `cas_mismatch` {expected, actual} — re-read, re-plan |
| `if_node_rev` on an `fm_key` target (`prop_rev`, §2.1) | one frontmatter key | did this key move? | `cas_mismatch` at key grain |
| **scoped fingerprint** `{scope, fingerprint}` | any PATH node: root, folder, file leaf, or `absent` | is this subtree still what I planned against? | `fingerprint_mismatch` {expected, actual, scope} |
| **forest fold** (pattern/selector/sql-provenance premise, §4.3.1) | a derived match set | is the set I derived still exactly this? | `fingerprint_mismatch` naming the set premise |
| workspace token (root scope — `if_fingerprint`) | the world | is the world still what I planned against? | `fingerprint_mismatch` — resync |
| `fingerprint {scope}` op | any PATH node | mint the current token at a scope (root default) | `scope_unresolved` |
| `diff` | range of fingerprints | Delta batches between two cursors | `fingerprint_unknown` outside retained history |

**Scope rows, their law:**

- **`absent` is a value, not an error.** A lawful path with no node mints the
  reserved non-hex spelling `absent`; so does a path whose prefix is gone
  (`a/b/c` with `a/` missing), which creation guards plan on. `scope_unresolved`
  (fix class) is refused only where a path escapes the root, conflicts in kind
  with an existing prefix entry, or names a §4.4 collision.
- **Raw-byte names are addressable** through the `scope_bytes` arm (base64url
  raw segments) beside UTF-8 `scope`; mint and guard serve both (§9;
  `wire-contract.md` §5.4).
- **Guard-path freshness:** at check time the engine refreshes the premise's
  extent through the watermarked memo (§6.2), so cost follows that extent.
  Fast path: the stamp compare (§6.3); extent refresh is the floor.
- **Radix vertices hold no scope** (§4.3): nothing below a path node is
  addressable, so the ladder bottoms out at the file leaf and `absent`.

**`fingerprint` op** — bare mints the world cursor; scoped form per
`wire-contract.md` §5.4. Under `scoped-guards`:

```jsonc
→ {"id":7,"op":"fingerprint"}
← {"id":7,"ok":true,"body":{"fingerprint":"b3:807b69c6…","seq":N}}
→ {"id":8,"op":"fingerprint","scope":"a/target.md"}
← {"id":8,"ok":true,"body":{"fingerprint":"b3:…","seq":N,"scope":"a/target.md"}}
```

A lawful empty path answers `fingerprint: "absent"` and still echoes the scope
pair. `scope` with `scope_bytes` refuses `bad_request`.

**Three errors, three facts, never flattened:**

| refusal family | the fact | the recovery |
|---|---|---|
| `fingerprint_mismatch` {expected, actual, scope} | the premise moved | re-read that scope, re-plan |
| `scope_unresolved` | the premise cannot be evaluated there | fix the path |
| cursor family: `fingerprint_unknown`, dead instance, **`fingerprint_version_retired`** | too old: a seq past the ring, a reaped instance, a retired hash law (§4.2.5) | re-derive and resume, with the resident tree a scope-fold compare, never a full relist; on `fingerprint_version_retired` the law moved, not the premise: re-mint |

**Ordering on one write:** widest first — root token, folder scopes, then
per-edit `if_node_rev`; a failing wider premise skips narrower work.

**What each layer never does:** the engine never decides *when* a guard is
required (host policy — `wire-contract.md` §5.3); hosts never compute hashes
(node_rev and fingerprint are opaque equality tokens).

**Consistency with the three laws:** disk stays the only durable truth (memo,
ring and tree are memory; the checkpoint is disposable, §6.5); recovery is
re-derive; the engine answers "what changed", policy decides what to do about
it.

## 8. Interaction with the write plane

- `splice`: optional `if_fingerprint`; transition fields per
  `wire-contract.md` §4.4; `fingerprint_after` is the own-write overlay's fold
  (§6.1), never a re-read. `scope`, `guards[]` and `scope_bytes` are
  capability-advertised; un-negotiated use by a frozen v2 session refuses
  `bad_request` (`wire-contract.md` §5.4).
- Node objects and `resolve`: node_rev (§1–2) is the hash law for CAS tokens.
- Caps advertise `fingerprint`, `diff`, `splice.if_fingerprint` and related,
  not a `guard` op. Errors: `fingerprint_mismatch`, `fingerprint_unknown`,
  `scope_unresolved`, `fingerprint_version_retired` (not `root_*`); §7 splits
  them three ways.
- Routine writes route through the daemon: the CLI rides its resident tree
  over IPC; `LOCK_EX` on `write.lock` is takeover and recovery only.
  Lease, intents, parallel disjoint commits and the plain-fsync class are
  authority-contract law; publication (step 6: reservation algebra,
  checksummed `O_EXCL` intents, the one state owner's contiguous root chain)
  is `crates/wire-serve/src/publish.rs`, disk primitives
  `crates/fs/src/intent.rs`, lease half `authority.rs`. The live write door
  keeps its interim flock until the cutover flips routing. `apply_batch`'s
  pre-image verify is the in-process second-writer refusal under daemon
  routing (`docs/laws.md` Amendment).
- The effects lane (`run`, script-with-effects) is unguarded by rule
  (`run-plane.md` holds the paragraph), yet every effects write rides the same
  write choke-point and maintains the resident tree (leaf update, chain
  refold, §6.2 watermark) — maintenance, not a guard.
- **File death mints no terminal hash — the death Delta is the record.** A
  guarded `remove` (`wire-contract.md` § A.3) unlinks the leaf; the next fold
  composes the tree without it under the §4 encoding, and law 2's child map
  re-canonicalizes as if the entry never existed (§4.2.2). The terminal facts
  are the removed file's last rev (`file_rev_before`, confirmed by the
  remove-what-you-read CAS) and the workspace fingerprint transition, both
  carried by the death Delta (`change:"deleted"`, `wire-contract.md` §7.1).
  No tombstone leaf or on-disk marker: disk stays markdown only, and history
  past the ring re-derives to a world where the path is absent (§7).

## 9. Normalization rulings (closed for v1)

- **Names: raw bytes, byte-order sort, no unicode normalization.** The
  fingerprint never crosses hosts, so NFD/NFC divergence cannot bite it.
  Revisit only if fingerprints travel between machines: then NFC at hash time,
  flagged proto-visible.
- **Name truthfulness:** every fold carries the raw on-disk name bytes end to
  end. Conversion is legal only in display layers (error prose, listings), and
  only where two-way convertible with zero loss for the servable set. The
  display form for a name with no UTF-8 spelling is escaped: `\xNN` for
  invalid bytes, `\\` for a literal backslash.
- **Non-UTF-8 names: hashed truthfully, addressable via `scope_bytes`,
  unservable on the UTF-8 read faces.** Such a member's leaf enters the root
  with the exact name bytes; mint and guard take the raw-byte arm
  (`scope_bytes`, §7).
  Wire paths are JSON strings: the member serves no spans, the serving
  snapshot (`DomainFiles`) holds only UTF-8-named members, and a watch delta
  cannot name it — frame fingerprints stay truthful and §6/§7 resync covers
  the gap. macOS refuses such names (errno 92); Linux is
  the reachable platform.
- **Symlinks: skipped silently** — the addressing jail confines them; an
  in-tree target is hashed at its real path. Accepted cost: retargeting one
  does not move the fingerprint.
- **Content: raw bytes always** (§2, §3). CRLF, trailing whitespace and BOM
  all hash as written.
- **File/dir name collisions: both kinds hashed.** Law 2 hashes both (§4.4 —
  nothing sits outside the fold), lints the build loudly, and refuses
  `scope_unresolved` at mint and guard on the colliding path. Raw name bytes
  are the trie's key bytes; byte-order sort is slot and forest ordering
  (§4.2.2, §4.3.1).

## 10. Open questions for architecture review

1. **node_rev width** — 16 hex (64-bit) per §1; the contract's 6-hex examples
   are non-normative. The `resolve` freeze amendment should state it —
   objection to 16?
2. **Ring bound** — **256 roots**, `wire-contract.md` §13; older ranges answer
   `fingerprint_unknown` → full resync, never wrong data.
3. **Hash domain** — `wire-contract.md` §12 (md-only + `meridian/domain.md`);
   the leaf rule here must stay aligned with that domain filter.
4. **Symlink retarget invisibility** (§9) — accept, or hash the target path as
   a pseudo-leaf?
5. **Multi-file atomic batch** — limit in `wire-contract.md` §6.5; vocabulary
   is `if_fingerprint` + batch `splice`.
6. **`diff` payload cap** — a stale fingerprint can name thousands of paths:
   cap + `truncated:true`, or `fingerprint_unknown` past a threshold?
   (`wire-contract.md` §18 row 2 struck the mismatch `changed` field; only the
   `diff` half is open.)
