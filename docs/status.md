---
type: reference
id: status
status: standing
description: What the binary exposes and verifies today, reproducible from the commands shown. Also the home of R12, the armed-plane exit reading.
owns: [what the binary exposes today, R12 — the armed-plane exit reading]
---

# Status

A **descriptive** snapshot of the shipped operator surface: what the `mrd`
binary exposes and verifies today. Numbers are reproducible from the commands
shown — prefer running them to trusting this prose.

This page describes behaviour as shipped; it does not rule it. Wire **design
law** lives only in `wire-contract.md`, the one standing contract, and design
wins on conflict.

> Standing law: `README.md` (process and standing corrections) and `wire-contract.md` (the wire contract).

## Build

- Toolchain: Rust edition 2024, `rust-version = 1.96`.
- `cargo build` builds the twenty-seven default members (engine planes,
  `workspace`/`cache`/`registry`/`mrd` CLI foundation, attestation's `git`
  plumbing leaf); `perfsuite` is outside default-members (28 members total
  under `crates/`) and needs `cargo build -p perfsuite`.
- Fork: `pulldown-cmark` is rev-pinned via `[patch.crates-io]` (`obsidian`
  branch); see the workspace `Cargo.toml`.

## Wire surface

What the wire offers, in two readings: the design law, then what the binaries
ship today.

**Design law:** the content-hash noun is **`fingerprint`** (the workspace
content hash); to **mint** is to issue one of these tokens. Mint addresses are
**segments only**. Ops: `hello`, `toc`, `cat`, `extract`, `read`, `resolve`,
`links`, `splice` (only write), `fingerprint`, `diff`, `sub`; standing
additives `plan_edits`, `pin`, `create`, `hello.identity`, …

**As shipped** (may lag design; gaps are debt, not law):

- The daemon answers protocol 1 as `meridian-daemon/1.1.0` (derived:
  `concat!("meridian-daemon/", env!("CARGO_PKG_VERSION"))`); its socket is
  the only host — no stdio sidecar (wire-contract §3.3).
- Binaries still carry a dual negotiation path and some legacy
  `root`/`if_root` spellings in code and caps tables; standing emission and
  agent teaching use `fingerprint`/`if_fingerprint`/segments.

Capabilities agents should assume (design):

```
hello (+ identity.build)
toc cat extract read
resolve links links.require_fingerprint
splice splice.if_node_rev splice.if_fingerprint splice.dry
splice.receipt splice.verdicts splice.plan_edits splice.pin
fingerprint diff sub create
```

Also standing:

- `meta.duration_us` on dispatched responses; composed-read authz facts
  (`span`/`content_span`/`anchors[]`);
- a `fingerprint` on each served section row of sections-mode reads
  (pin-proof token, wire-contract § A.3); reads mint nothing and carry no
  `actor`;
- pin/error codes: `wire-contract.md` § A.

Some host fields still emit a **joined display string**. That is leftover debt,
not address law.

## Workspace CLI

`mrd` (`crates/mrd`) is the operator CLI over the workspace foundation. Four
house words recur below. A **door** is a place where a request enters the
engine. A **face** is one rendering of a verb's answer, human or `--json`. A
**leg** is one branch of that answer, served or refused. A **drawer** is one
workspace's own on-disk cache directory. The verbs:

```
mrd init [PATH] [--name NAME]
 declare the root (PATH's own MERIDIAN.md,
 `type: meridian-root`), register its drawer, reconcile
 shadowed descendant drawers
mrd unregister [PATH] drop the daemon entry (if a daemon answers) + its drawers.
 This includes the current projection drawer and the
 version-independent parsed-document and checkpoint
 drawers. The daemon
 drops its resident `sql.duckdb` handle with the entry,
 so the next `mrd sql` cold-builds a fresh file instead
 of serving the removed one (the repair route the held
 `--rebuild` refusal names).
 A PATH whose directory is already gone is matched as
 given — `Registry::unregister`'s own fallback key, and
 the stale-entry class a sweep leaves behind. A vanished
 path keyed by nothing refuses (exit 2) rather than
 reporting the never-registered clean no-op — and that
 refusal names only what the run checked: the registry
 only when a daemon answered, the drawer only when the
 cache root resolved and the drawer directory could be
 probed. An unchecked half is reported as unchecked —
 "the registry was NOT checked", "the drawer could not
 be examined (…)" — and the unknown stays open, instead
 of asserting an absence nobody looked for. `--json`
 spells that null: `drawer_removed: null` with the
 reason under `drawer_unexamined`
mrd resolve [PATH] report how a path resolves — the tier that answered and
 the root it named (read-only; writes nothing). PATH
 also takes the agent-plane `root:path` spelling: a
 rooted ref answers WHERE THE REF LANDS — the physical path, the
 rooted lane, the bound root and its workspace, and
 the canonical `root:path` spelling — resolved through
 the read door's seam with no daemon contact — and
 what sits at that path now: `file: present`, `file:
 absent` or `file: directory` (`--json`: `file`), one
 stat (`unknown` when the stat itself fails). Absence
 is never a refusal: a birth resolves its path before
 the record exists, so the exit is 0 whether or not a
 file is there. A typo'd or unbound root refuses as a
 root problem (exit 1, the seam's refusal family, the
 bound names enumerated), never a literal-path lookup
 of the colon-bearing string. A `#` fragment refuses:
 resolve answers at path grain
mrd links [PATH] the corpus edge map (whole corpus, or one file),
 answered by the daemon (auto-spawned) or in-process
mrd read <PATH>[#FRAG] [--section SEL]
 the composed read: addressing + content + render at
 ONE engine snapshot (daemon or in-process; human
 output is the rendered text verbatim). PATH takes the
 agent-plane `[root:]path` spelling (address-grammar
 §4.1 colon law): a rooted ref binds to the named
 root's workspace from the machine mount table
 (~/MERIDIAN.md, read fresh per call — the same
 name→workspace binding a wire client and the engine's
 pin-cross-root lane resolve), then reads the rel half
 inside that root, warm and degrade alike. The root
 reading wins unconditionally — a head colon is never
 a literal path, so a typo'd or unbound root refuses
 with the bound names enumerated (the pin door's
 refusal family, exit 1, {workspace,error} under
 --json) instead of degrading into an ambient lookup.
 The rooted lane spans EVERY page-taking door
 (address-grammar §4.6): read,
 fingerprint, resolve, links, walk, repair, realise,
 run, rules, put (TARGET and --scope),
 rm, pin (PAGE; TARGET was already cross-root), and
 script --files — one resolution seam, the page's tree
 governing conventions and receipts. The preset lane
 (unfold/reconcile/new) refuses rooted refs with a
 teaching until it rides the daemon (§4.6, the stated
 exception); non-page arguments (arm --at, sql,
 test --history, status --cwd) stay as they are. SEL is a
 heading chain, a `^id`, or a dewey ordinal — the
 chain joins on `/` and that delimiter is dead for
 heading text (§ the joined selector coat). A section
 read is bounded: at most 20000 words served and 64
 distinct selectors per call, refused never truncated,
 with repeated selectors collapsed and the collapse
 stated. The section map is never word-bounded — it
 prices every section (`words`) before you ask for one,
 and it is the way back in from a refusal. When the
 daemon's hello serves the `scoped-guards` cap
 (wire-contract §5.4 family), a `--json` read also
 captures the read file's scoped token through the
 §4.7 mint arm — one extra `fingerprint {scope}`
 exchange on the same connection — and carries the
 mint body as the frame's `mint` key beside `read`;
 the wire `read` body's own `fingerprint` stays the
 ambient world token (§5.1, unchanged). No cap, the
 human face, or the in-process degrade: no mint call,
 frame byte-identical to before. A mint the daemon
 refuses after advertising the family is a loud
 refusal, never a silent omission. The standalone door
 is `mrd fingerprint` — folders and raw-byte names
 mint there, no read required
mrd fingerprint [PATH | --scope-bytes B64] [--json]
 the standalone §4.7 mint door: bare, the §5.1 world
 token (v2-identical, no cap needed); PATH, the named
 node's scoped token — workspace root, folder, or file
 leaf; `--scope-bytes B64` (base64url over the raw
 path bytes), a node whose name the UTF-8 `Path` noun
 cannot carry. PATH takes the agent-plane `[root:]path`
 spelling (address-grammar §4.1 colon law, the read
 door's own rooted lane, one resolution seam): a
 rooted ref binds to the named root's workspace from
 the machine mount table and mints the rel half's node
 THERE — the token that root's own workspace mints,
 never an `absent` minted against the ambient
 workspace's literal string. The root reading wins
 unconditionally: a typo'd or unbound root refuses as
 a root problem with the bound names enumerated (exit
 1, {workspace,error} under --json), never `absent` —
 an `absent` for a misspelled root is a permanently
 true premise whose guard can never fire. A genuinely
 missing path inside a BOUND root still mints `absent`
 (§5.6 lawful absence). A `#` fragment on PATH refuses
 at path grain, rooted and ambient alike (exit 1,
 {workspace,error} under --json — the resolve door's
 posture): a mint binds a node, never a section, so
 splitting the fragment off would mint the WHOLE FILE
 under a section echo — a §4.7 desync frozen into the
 receipt — while the ambient literal would miss and
 mint a permanently-true `absent`. A name carrying a
 literal `#` mints through `--scope-bytes`. On a
 rooted mint the scope
 echo is the caller's rooted spelling and {workspace}
 names the root's bound workspace — token and address
 stay paired in the caller's own frame (the §4.7
 desync guard); the wire carries the rel half only.
 The echo is copy-pasteable as minted: `mrd put
 --scope` accepts the rooted spelling for the
 workspace it writes, so token and echoed scope paste
 from one mint into one put verbatim.
 `--scope-bytes` stays ambient — raw bytes carry no
 root head. Exactly one spelling — a mint names ONE
 node (§4.7); both refuse at parse, exit 2. Scoped
 arms ride only when the daemon's hello serves
 `scoped-guards` (taught refusal at exit 2 otherwise,
 nothing sent). The answer is {fingerprint, seq,
 scope|scope_bytes} with the request's spelling echoed
 beside the token (the §4.7 desync guard); a lawful
 path with no node answers the reserved token `absent`
 (§5.6). `--json` answers {workspace, mint} on the
 served leg and {workspace, error} on a refusal. Exit
 triad: 0 minted / 1 engine refusal / 2 bad invocation
mrd put <PATH> [--dry | --validate] [--force] [--actor A] [--now T]
 [--if-fingerprint FP] [--scope PATH | --scope-bytes B64]
 [--receipt PATH#ANCHOR] [--field K=V]... [--json]
 the batch write: the edits ride stdin as a BARE JSON
 array — the VALUE of the wire §4.4 `edits` field, not
 the request object around it (id / op / path are
 argv's here) — as a wire `splice` to the running
 daemon (authenticated IPC; no direct-publication
 fallback). The daemon must come up (`mrd daemon`, or
 the next call auto-spawns it). A
 guardless put is a wire client: fingerprint-or-force
 applies (`--force` or `if_node_rev`). `--scope PATH`
 narrows the `--if-fingerprint` premise to the named
 node (wire-contract §5.4): FP is then that node's
 scoped token from the §4.7 mint arm, not the world
 value — a disjoint sibling's birth no longer refuses
 the put. The scope takes the agent-plane `[root:]path`
 spelling (address-grammar §4.1 colon law, the mint
 door's own seam): a rooted scope is accepted exactly
 when the named root binds the workspace this put
 writes — the spelling a rooted §4.7 mint echoes
 pastes beside its token verbatim — and the wire
 carries the rel half only (the §5.4 `scope` field
 stays workspace-relative on the wire). The root
 reading wins on a head colon, never a literal node
 name: a bound root whose workspace is NOT the one
 this put writes refuses naming both workspaces, and a
 typo'd or unbound root refuses as a root problem with
 the bound names enumerated (exit 1, {workspace,error}
 under --json, the seam's refusal family) — a rooted
 scope never surfaces as the §5.5 "no premise covers"
 coverage refusal. The write TARGET takes the rooted
 spelling too (address-grammar §4.6): a rooted put resolves to
 the named root's workspace and writes there under
 that tree's law; the wire still carries the rel half
 only. The pair law is
 the CLI's own wall: `--scope` without
 `--if-fingerprint` is half a premise, exit 2.
 The §1 path law is the same wall: a `--scope` spelling
 the law refuses (absolute, `.`/`..`/empty segment, or
 empty — the unquoted-shell-variable mistake) refuses
 at exit 2 before any dial, teaching the law, naming
 the flag, the respell when the spelling lies inside
 the workspace, and the recoveries: a scoped token
 binds the exact spelling the §4.7 mint echoed
 (`mint.scope`), and without `--scope` the premise is
 the §5.1 world fingerprint. Under `--json` this wall
 answers the `{workspace, error}` envelope on stdout.
 `--scope-bytes B64` is the same premise for a node
 whose name the UTF-8 `Path` noun cannot carry: B64 is
 base64url over the raw path bytes (§5.4), FP is the
 token the §4.7 `fingerprint {scope_bytes}` mint
 echoed, and the pair rides the wire as one `guards[]`
 entry — `scope_bytes` is a top-level field on NO
 write door (the §5.4 field matrix). Exactly one of
 `--scope`/`--scope-bytes`: two spellings of one
 premise refuse at parse, exit 2. The pair law and the
 cap wall hold for it exactly as for `--scope`; the §1
 path-law wall does not apply (raw bytes are the names
 that law's noun cannot spell), so the face refuses
 only the empty spelling, and an undecodable base64url
 is the engine's taught refusal at exit 1.
 Cap-aware: when the connected daemon's hello does not
 serve `scoped-guards`, a scoped put refuses with a
 teaching at exit 2 before any engine write — the
 daemon cannot check the premise, so nothing is sent.
 The face teaches
 the grammar itself: `--help` states the target
 shapes ({"hpath":[…]} / {"anchor":"…"} / {"fm_key":"…"})
 and the nested edit shapes ({"match":{"old","new"}} /
 {"put":{"at","text"}}) with a working batch, and a
 malformed-stdin refusal repeats that working shape
 beside the decoder's own words. `--json` is the machine
 face on BOTH legs: a commit answers {workspace, put};
 an engine refusal answers {workspace, error} on stdout
 (the engine's §8 error body, v3 vocabulary — never
 empty stdout) beside the human stderr line, exit triad
 unchanged. The human commit face prints one line per
 FIRED intent beside the fingerprint —
 `fired: <rule_id> <action> → <target> (receipt <addr>)`,
 target omitted when the intent carries none, the
 receipt address VERBATIM (the pairing key delivery
 faces echo as `correlation`) — what the write armed,
 never that anything was delivered; a workspace with
 no armed hooks prints exactly what it always did
mrd rm <PAGE> --rev <FILE_REV> [--if-fingerprint FP] [--dry] [--actor A]
 [--now T] [--json]
 guarded file death (wire-contract § A.3 remove door):
 the write model's third mutation beside `new` (birth)
 and `put` (edit), through the daemon `remove` door over IPC
 (remove-what-you-read CAS + referential check + armed
 gate; no direct-write fallback). `--rev`
 is the page's whole-file rev from a prior read,
 REQUIRED — the engine demands it from every origin and
 there is no `--force` on this door. A page with inbound
 wikilinks, embeds, ambient meridian-lock pins, or
 wikilinks in frontmatter values refuses
 `remove_refused` naming every referring file, its
 edge kind (with the key, for a frontmatter one), and
 its count — unlink those edges,
 then rerun. `--json` answers both legs: a removal
 {workspace, rm}; an engine refusal {workspace, error}.
 Exit triad: 0 removed|dry / 1 refused / 2 bad
 invocation
mrd move <OLD> <NEW> [--dry] [--immutable PREFIX]... [--json]
 the move door (`move.md`): rename or move a page or a
 directory inside ONE root and rewrite every reference
 the resolver says would break — body wikilinks and
 embeds (the target slot only; fragment and alias kept),
 frontmatter wikilinks, frontmatter rooted strings
 naming this root, meridian-lock `object:` rows, and
 `.canvas` node slots (a file node's path and a text
 node's wikilinks; every other byte of the JSON kept) —
 in-process, never a wire op. A reference that still
 resolves is byte-untouched; a rewrite keeps the class
 the author wrote (full path / shortest unique suffix /
 bare name). NEW ending in `/` or naming an existing
 directory lands OLD under it. `--immutable PREFIX`
 (repeatable): a file under it keeps every word its
 author wrote — a breaking wikilink, embed, frontmatter
 link, rooted string or canvas node slot is reported
 with path, line, old and new spelling and left as
 written. Its meridian-lock `object:` rows are
 repointed there as anywhere else — the path only,
 engine bookkeeping, never a re-pin.
 `--dry` prints the whole plan and
 writes nothing; the real run prints the same plan as
 its receipt plus the link census read back from disk.
 Refuses NEW occupied, a cross-root pair, OLD or NEW
 under an immutable prefix, and a bare link the move
 would leave ambiguous — every pair named, nothing
 written. Exit triad: 0 moved|dry / 1 refused / 2 bad
 invocation
mrd pin <PAGE> <TARGET>#<SELECTOR> [--fingerprint TOKEN] [--vibe] [--dry] [--json]
 mint a meridian-lock pin: PAGE records the claim,
 TARGET#SELECTOR is the content being attested
 (heading path / `^id` / dewey — see § mrd pin).
 `--fingerprint` supplies the § A.3 proof token —
 optional on this door, verified whenever supplied
mrd pin --refresh <PAGE> [--accept] [--dry] [--json]
 re-pin every row of PAGE's meridian-lock, in lock
 order, after a rehearsal that carries each row's
 recorded fingerprint as its proof; a drifted row lands
 only under --accept (see § `mrd pin --refresh`)
mrd pin --retire <PAGE> <TARGET>#<SELECTOR> [--dry] [--json]
 drop one row of PAGE's meridian-lock, named as the row
 records it (the `§` path `mrd walk` prints); the target
 is never read (see § `mrd pin --retire`)
mrd repair [PAGE] [--dry] [--json]
 lost-pin repair: walk the repository's own history for
 the content of pins whose evidence is gone (both planes
 dark — the live target no longer verifies the
 fingerprint AND git no longer holds the recorded blob),
 and repoint each recovered pin's hash at the durable
 blob carrying it. No match anywhere in history is a TRUE
 LOSS, reported and never auto-fixed
mrd retire <report|mark> [--id ID] [--dry-run] [--expect-root ROOT]
 the type-2 retirement DSL: report labels measured vs
 declared; mark sweeps the `~~term~~ replacer (retired: ID)`
 markers over meridian-retire blocks (idempotent; REQUIRES
 --expect-root unless --dry-run — quiesce other writers and
 commit the vault first)
mrd walk <PAGE> [--down] [--depth N]
 the context-assembly listing over the pin graph;
 every answer cites the revs it read. Served by the
 resident daemon (wire-contract § A.10; auto-spawned as
 for read and links), in-process when no daemon accepts
 the connection — the degrade voiced on stderr, stdout
 identical. A daemon that accepted it is waited on or
 refuses; no corpus is built beside it
mrd rules [PATH] [--workspace | --user] [--json]
 the effective-rules print verb: what governs at PATH
 after id-based override resolution — winner first, the
 pages it shadows beneath it, plus a separate armed
 column read from the attested armed set (read-only)
mrd arm <ID> --mode <off|warn|block|armed> --rev <16HEX> [--at DIR] [--json]
 the ARM act: resolve ID at the arm root (--at, a
 workspace-relative directory, default `.`), admit the
 attestation only if the live page rev equals --rev,
 and pin the winner into meridian/armed-rules.md. A
 check or query arms off|warn|block, middleware (alone
 or with a query) off|block, a hook off|armed
mrd arm <ID> --remove [--at DIR] [--json]
 delete the (ID, arm root) row when its mode is off;
 refuses an armed row, an absent row, and the last row
 (armed-plane.md § Part A3 is the law; exit 0 removed /
 1 refused / 2 bad invocation)
mrd config the MERIDIAN.md config plane: resolve the bootstrap
 (MERIDIAN_CONFIG, then $HOME/MERIDIAN.md) and print path,
 state, origin, rev/fingerprint, the BOUND mount table, and
 declared tools — this verb PUBLISHES the mount table.
 It resolves in THIS process from THIS process's env, and
 says so on BOTH faces: the human line "answered by: this
 process", `--json` at the `answered_by` key. A serving
 daemon reads ITS OWN env on EVERY mount-addressed path —
 `mounts`, `walk`, `sql`, cross-root read and write — so a
 wire client can be served a different table on any of
 them, not just on discovery; MERIDIAN_CONFIG set for this
 CLI never reaches that daemon. The refusal path says the
 same on stderr: a refused `mrd config` is THIS process's
 chain and says nothing about the table a daemon binds.
 What the daemon is NOT frozen on is the file's CONTENTS —
 it re-derives per call on a blake3 of the bytes
 (wire-contract § A.5), so editing the table the daemon
 already reads rebinds with no restart
mrd config get [KEY] [--json]
 the config plane's VALUE face: the same bootstrap chain,
 then the `^config` block in that file — a `starlark` fence
 whose `config()` returns this machine's config. Evaluated
 in the sealed kernel (standard globals only, `load`
 disabled, `EvalLimits::default()`); bare prints the whole
 returned value, KEY one member by dot-path
 (`repos_root.coscene-wiki`), resolved exact-key-first at
 every level so a member really named `a.b` stays reachable
 (§6a.3). The value is ARBITRARY — the engine declares no
 schema and reads no key of it (`meridian-md-schema.md` §6a).
 It prints the
 value and nothing else, so `r=$(mrd config get repos_root)`
 is the intended use: a string prints bare, any other shape
 prints as JSON, `--json` prints JSON for every shape. This
 verb never binds roots — an unbound root refuses `mrd
 config` and leaves this one answering. Exits: 0 value
 printed / 1 the chain, the block, the eval, or the key
 refused / 2 bad invocation
mrd check [--core] [--staged] [--commit-gate [--require-pins]] [--json] [-- PATH…]
 the pure READ validity verb: claim drift + the pin
 plane (pin verdicts + blob anchoring) + the armed
 plane (red armed rows, and every armed `rules/query`
 run over the snapshot — armed-plane.md § Part A3;
 `-- PATH…` limits query rows and pins to those
 paths); writes nothing, mints no receipt. WRITE HISTORY is NOT assessed (NOT
 CHECKED, never grey) — the engine keeps no memory;
 green means the world still matches the pins, not how
 it got there
mrd skill hook emit the commit-fence contract to stdout: the markdown
 IS the contract, the reader places it; writes no file,
 has no --json face (see § mrd skill hook)
mrd status [--cwd PATH] [--json]
 the bare drift + freshness summary (fetch-less;
 the lock planes ride the resident daemon,
 wire-contract § A.13)
mrd status --residency [--json]
 only a running daemon's residency controller report
 and kernel file watcher state: one request, never a
 spawn, no workspace resolved or built (see § The
 residency line)
mrd sql [--fresh | --snapshot] [--rebuild] [--cwd PATH | --root NAME] [--json] [--] <QUERY>
 **operator face** — SQL over an in-process projection
 of the corpus, served from the drawer's `sql.duckdb`
 cache when a cache root resolves, else an ephemeral
 `:memory:` build (NOT agent core; see § Operator SQL
 face below). A resident daemon that accepted the
 connection answers it, or the call answers `NO_VIEW`
 naming why; it never builds the corpus in-process
 beside that daemon (`wire-contract.md` § A.11, the CLI
 ladder). `--` ends the flags: the next argument is
 the query even when it opens with a `--` SQL comment.
 Exits 0 answered (any freshness state) / 2 the query
 failed (parser, binder, refused DML, `NO_VIEW`) or bad
 invocation — the same with and without `--json`;
 under `--json` a failed query still prints its
 `UNVERIFIED` document, the engine's words in `error`
mrd test --corpus <SPEC> the pre-arming corpus runner over synthetic changes
mrd test --history <WS> --rule <PAGE> [--spec <PAGE>]
 the same law replayed against the workspace's own past;
 --spec names the spec page whose ```golden fence
 declares the exceptions (its `rule:` must name <PAGE>)
mrd run <PAGE> [TASK] [-- ARGS]
 run a task block declared in the page's frontmatter
 (`--env K=V`, `--dry`, `--list`, `--json`,
 `--exit-passthrough` — the step's own nonzero exit code
 becomes the rc; a bash step's stderr is written to
 mrd's stderr before the report; see `run-plane.md`
 § The CLI surface)
mrd script [--json] [--expect-armed DIGEST]
 the script entry of the run plane: caller-supplied
 inline source on stdin, run as the caller through the
 one write path (`--json` emits the trace; the human
 face is non-normative — see `run-plane.md`).
 `--expect-armed` refuses BEFORE the splice unless what
 this run armed hashes to DIGEST — the commit half of
 the arm/commit split a gating host runs. BY DESIGN
 this door carries no `--scope`/`--scope-bytes`:
 the caller's `--if-fingerprint` stays the world-grain
 entry token, and the finer grain is the run plane's
 own automatic touch-set premises; wire callers
 may still send `guards[]` on the `script` op (§5.4)
mrd new <KIND> <ID> file birth: fill the def's template, validate, birth
 the first rev through the guarded create. A write
 door refusal (an armed rule) is the put door's
 refusal family on new, unfold and reconcile alike:
 exit 1, the refusal's line on stderr,
 {workspace,error} under --json
mrd unfold <PRESET> materialize a preset's declared scaffold
mrd reconcile <PRESET> reconcile the tree toward a preset's declared scaffold
mrd realise <PAGE> [--dry] [--json]
 the reconciliation loop: observe -> check -> apply
 (only on drift, once) -> re-check
mrd cache ls list the on-disk cache drawers; `parsed-v1` is
 the document snapshot, whose compatibility follows
 parser semantics rather than package/SQL versions;
 `checkpoint-v2` is the restart checkpoint, whose
 compatibility follows its own format and the hash
 law
mrd cache clean [--all] reap stale / orphaned / retired drawers. "Orphaned"
 means the workspace was OBSERVED gone: a workspace path
 that could not be examined keeps its drawer and is
 listed as kept (`skipped_unexaminable` in `--json`),
 because that lookup authorizes a removal
mrd daemon run the registry daemon in the foreground. It first
 raises its soft open-file limit to the hard one (on
 macOS to `kern.maxfilesperproc` when that is lower)
 and says both: `open-file limit: soft S -> N (hard
 H)`. At start
 and then at most once a day (the `.last-gc` stamp,
 shared with `init` and `unregister`) it runs the
 automatic sweep: a drawer more than 30 days past its
 last use, or one whose workspace was OBSERVED gone
 (the probe `cache clean` uses — an unexaminable path
 keeps its drawer), is removed unless its lock is held.
 Each minute it registers and stamps the drawers of
 its resident workspaces, so a workspace in use never
 ages out and never holds a drawer without a sentinel.
 It exits by itself, as at its idle horizon, once
 its registry directory (where its lock lives,
 under the cache root) is OBSERVED gone or no longer
 the directory its lock is on — read every 200 ms —
 and from the read that sees it, it writes no state,
 drawer sentinel, parsed cache or checkpoint, at its
 stop either. A directory that cannot be examined
 keeps it serving.
 `--successor` replaces a serving daemon without a
 window: it warms beside it from the same cache root,
 takes its socket, lock and idle connections
 (wire-contract §A.3, Succession), then prints
 `serving` on stdout; the daemon it replaced exits 0
 by itself, before or after that line. A successor
 that exits without the line failed, and the serving
 daemon is untouched unless it had already handed
 over and exited 0 — then no daemon serves. With no
 daemon serving it starts as `mrd daemon` and prints
 the same line
mrd --version the build identity, one line: package version + the
 tree the build read — a bare commit where that tree
 was clean, `<commit>-dirty` where tracked content
 diverged from it, `unknown` where neither could be
 read (read, never invented)
```

⛔ **`mrd --version` names the tree the build read, not your HEAD**; a bare
commit is not proof the build came from your commit. `build.rs` writes one of
three: bare commit, `-dirty` or `unknown`. None of them marks a fourth state —
a stamp never re-computed, because the binary was built from artifacts seeded
out of another tree whose git paths its freshness still watches. It reads as a
bare commit in a clean tree, read faithfully from a stale artifact of a
repository you cannot see.

`build.rs` reads `MRD_BUILD_SHA` (`env_sha()`) before the probe, so **the env
value is stamped verbatim, with no probe** — a supported input that can name
any commit. Supplying it to make a gate agree invents the answer; the supplier
owns that claim. Source: `crates/mrd/build.rs`.

⛔ **The first rung is the environment.** A supplied value passes the sha
match, the ancestor test and the watch-list grep unseen, so **an unset
`MRD_BUILD_SHA` is a precondition of every rung below.**

Then three checks:

```
env | grep MRD_BUILD_SHA                       # rung 0: the precondition. Any value voids everything below
mrd --version  vs  git rev-parse HEAD          # the SYMPTOM, in that dir, on that dir's own binary
git rev-parse --git-dir ; git rev-parse --git-common-dir   # the CAUSE: what "yours" means
grep -h rerun-if-changed target/debug/.fingerprint/mrd-*/run-build-script-*.json | sort -u
```

**The watch list.** The fourth command prints the paths the build script asked
cargo to watch. A watched path is **yours** when it sits under your own
`--git-dir` or `--git-common-dir` AND every `/worktrees/<name>/` segment in it
names your own worktree. Anything else is **foreign**.

- A common-dir test alone misses a foreign worktree of the same repository,
  which sits inside your common dir.
- The `/worktrees/<name>/` clause is the one check that fires at seed time,
  before HEAD moves and while the sha still agrees.
- Do not tighten it to "any absolute path": a linked worktree's own refs live
  in the common dir, so absolute paths there are expected. The predicate is *a
  different repository or worktree*.
- List every foreign path: the dep-info is a union, and several repositories
  can govern one tree.

⛔ **Only one file decides; never take a verdict from `output`:**

| | File | Read it for |
|---|---|---|
| **INSTRUMENT** | `target/debug/.fingerprint/mrd-*/run-build-script-*.json` | what cargo STORED and what it COMPARES — the verdict |
| **MISLEADING** | `target/debug/build/mrd-*/output` | what the script EMITTED — absolute by nature, understanding only |

Cargo relativises a path under the package root before storing it, so `output`
reads absolute where the stored form is relative. A check that globs `output`
therefore fires on every healthy donor-seeded clone. The absolute form is git's
own: `git rev-parse --git-path HEAD` is `.git/HEAD` in a main tree but
`…/.git/worktrees/<name>/HEAD` in a linked one, and `Path::join` drops the
manifest prefix for an absolute argument.

**The ancestor test.** On a disagreement, `git merge-base --is-ancestor
<baked-sha> HEAD` splits the readings: YES is ordinary staleness; **NO is not
yet the hazard**, because a cherry-picked landing puts your content under a new
sha, so a third rung decides.

**Patch equivalence, the third rung.** Run in the directory under test:

```
cd <the directory under test>                  # NOT the shared checkout you are standing in
git cherry $(git rev-parse HEAD) <baked-sha>
git show <baked-sha> | git patch-id --stable   # compare against the landing directly
```

`-` means the change landed under another sha — benign. `+` proves only that
this patch is not upstream: an amend replaces the patch where a cherry-pick
preserves it, so `+` alone cannot separate *never landed* from *superseded*.
Hence the reflog in the middle row:

| reading | verdict |
|---|---|
| `is-ancestor NO` + `-` | landed under another sha. **BENIGN** |
| `is-ancestor NO` + `+` + `git reflog` shows `commit (amend)` there | **the HANDOVER SENTENCE is stale**, not a hazard. Verify the dir and land what is in it |
| `is-ancestor NO` + `+` + no such reflog entry | the foreign-checkout **HAZARD** stands |

- **Empty output is a third answer, not a pass.** `git cherry` prints nothing
  when the baked sha is already an ancestor of the HEAD given — so the shared
  checkout prints silence where the tree under test answers `+`. Name the HEAD,
  stand in the directory under test, and treat empty as *wrong tree, re-run*.
- **Do not use tree identity.** Hunting the sha's `^{tree}` in `<base>..HEAD`
  holds only when the re-land sits on the same parent; a cherry-pick onto a
  moved base makes a different tree, the normal landing shape here. Tree
  identity is a special case of patch equivalence and must not be used alone.

⚠️ Run the first check against the binary in that directory's own `target/`,
never a PATH-resolved `mrd`. The installed engine is held behind the tree by
design, so it disagrees with HEAD in every development tree; that is the pin
working. For an installed release compare the tag
(`git rev-parse v1.0.0^{commit}`).

**Builds after `2500a4be` cannot enter this state**: the identity probe watches
a sentinel inside its own `OUT_DIR` and no git path, so nothing foreign is left
to inherit.

`mrd help` is the authoritative surface: flags, refusal legs and per-verb exit
codes live there.

**The exit triad is one law across the engine-backed verbs (read / put / pin).**
Exit 1 is the engine refusing, `bad_request` included. A §4.4 batch the engine
judges invalid — overlapping regions, a multi-line upsert value — is a
well-formed invocation the engine refused. Exit 2 is the CLI's own refusal —
an unknown flag, malformed stdin, a contradictory flag pair — before any engine
contact. A script branches on the exit alone: 2, fix the invocation; 1, read
the engine's message.

**The line is shape vs value.** The CLI refuses only shape: an unknown flag, or
stdin that is not the §4.4 batch shape (a field outside an edit object's closed
set included). Every judgment on a value inside a legal shape — a block id
outside the §2.4 charset, an `old` that matches nothing, an overlapping region
— is the engine's, at exit 1 with its structured `--json` frame. A strict CLI
decoder must not apply value laws: that turns an engine refusal into a
bad-invocation report and blanks the `--json` frame the caller branches on.

### Teaching rows — five true facts about this face an agent would not predict

Each row is lawful behaviour, not a defect; it only surprises a reader who
arrived from `wire-contract.md`.

**`<PATH>#FRAG` is a MAP FILTER, never a body read.** `mrd read
notes/plan.md#Goals/Q3` serves the subtree's toc row — address, span, rev — no
body; `--section SEL` serves bodies. A `frag` scopes the subtree, not content.
The usage line prints `<PATH>[#FRAG]` beside `[--section SEL]`; `#FRAG` on a
section returns a map at exit 0.

**`mrd put` / `mrd pin` / `mrd rm` / `mrd retire mark` are wire clients.**
Authenticated IPC to the daemon: hello + socket-law identity check. There is
no direct-publication fallback: when the daemon is down the CLI face refuses
at exit 2 and names the recovery (`mrd daemon`; shorten `XDG_CACHE_HOME` when
sun_path is the cause), never writing locally. Auto-spawn still runs. A
guardless put needs § A.1's fingerprint-or-force: `--force` or `if_node_rev`.
`--dry` is the daemon rehearsal, no in-process candidate diff. A commit rides
the daemon epoch, so `seq` is the ring's, never `0`.

**CLI write retry on `workspace_busy`.** Every verb routed through `write_ipc`
(`mrd put`, `mrd rm`, `mrd pin`, `mrd pin --retire`, `mrd pin --refresh`,
`mrd retire mark`) retries a `workspace_busy` refusal with jittered exponential
backoff (2 ms floor, 128 ms ceiling within 2 s, 500 ms ceiling past 2 s) inside
a 2 s default budget (matching the daemon's ordinary write budget), overridden
by `MERIDIAN_BUSY_WAIT_MS` (`0` disables retries for pure non-blocking
refusal). Multi-row `mrd pin --refresh` shares one busy-retry budget across the whole
refresh (debited only on `workspace_busy` waits, never on connect time or
healthy RPCs) and stops rehearsal on `workspace_busy` so an N-pin page never
multiplies the wait by N. Only `workspace_busy` is retried — a busy
refusal commits nothing and
the engine re-checks every guard (`--if-fingerprint`, `--scope`, `if_node_rev`,
`if_file_rev`, pin proof) on each attempt, so a retry never lands on a moved
premise. When the budget runs out, the refusal text (stderr and `--json`'s
`error.message`) keeps the engine's words intact and appends
`[client waited <dur> over <N> attempt(s) against a <budget> busy-retry budget]`.
Other write verbs keep their own policies: `mrd script` is single-attempt by
spec (retry belongs to the host), `mrd move` already waits 5 s for the write
lock (`relocate::LOCK_WAIT`), `mrd run` already retries `workspace_busy` under
`MERIDIAN_BUSY_WAIT_MS` (default 10 s), and `mrd arm` / `mrd repair` /
`mrd new` are in-process operator or preset verbs outside `write_ipc`.

**A `--json` face answers `{workspace, error}` on EVERY leg that can refuse.**
`mrd read --json` answers it on all-fail, ambiguous, duplicate-anchor,
unaddressable-host, §2.4 charset and ambiguous-domain, like `mrd put --json`.
The envelope carries the §8 error body in the v3 vocabulary — A.3's `reason`
and `candidates` included — on stdout, beside the unchanged human stderr line
and exit triad.

**Two legs where the envelope is owed:**

| # | leg | what an envelope-less `--json` stdout would serve |
|---|---|---|
| 1 | the ambiguous-domain refusal (`io_error`, two domain configs) | **EMPTY** — §8's `{cause}` and its remedy swallowed on both faces |
| 2 | the §2.4 charset violation at the unified decoder | **NOTHING** — where a structured frame carrying `code` and `recovery` is owed |

**`io_error` carries its `{cause}` onto the human face.** §8 computes
`io_error{cause}`: the ambiguous-domain refusal names both config files and
which one to delete. The cause is rendered verbatim, nothing invented.

**The human read face carries no VALUE plane.** `props` rows (A.3) are
machine-face facts. `mrd read` prints the rendered text verbatim, so
frontmatter values arrive only as rendered source; read `--json` for the
decoded value and its `prop_rev`.

### The joined selector coat — one dead delimiter, two escapes

A *selector* names one section inside a page. `--section SEL` and `mrd pin`'s
`#SELECTOR` share one human-string door, `wire::ReadSel::parse`. Its heading
arm joins on `/`, so **a heading whose raw text carries `/` is not addressable
by the joined spelling** — it misses rather than serving a different section.
Widening the coat is a C2 change, reserved by ruling (`laws.md` D-1).

- **Per delimiter, per ingress**: `#` is not a delimiter here, so
  `--section 'Top/C#D'` serves, and `PATH#FRAG` splits on the FIRST `#` only —
  `notes.md#Top/C#D` is a frag-scoped map.
- **Two escapes, both published by the toc row the caller already read:** the
  **dewey ordinal** (`--section 1.2`) and the **raw heading segments** as the
  wire's hpath array (`{"hpath":[{"h":"Guide"},{"h":"A/B"}]}`), one entry per
  heading, no joining. The machine plane addresses and pins such a heading
  end-to-end; only the joined coat cannot spell it.
- A miss **teaches both escapes in the refusal**.

### Operator SQL face — `mrd sql` (NOT agent core)

**Normative framing (`wire-contract.md` §10.3–§10.4; `README.md` standing C):**

- Agent core = parse + hash + §4 fact ops (`toc` / `cat` / `extract` / `read` /
  `splice` / …). Orientation surfaces that assume a SQL board are **not** wire
  ops, never the agent path.
- Nothing on the agent path assumes SQL/DB; no wire op, field, or error
  **names DuckDB** (§10.4).
- No `view_path` wire op, no daemon-published `view.duckdb`, no `mrd view` verb
  (§10.4): the projection is the sql face's own, built per query or served from
  the drawer's `sql.duckdb` cache.
- The face also projects **`.base` (Obsidian Bases) files** — relations `base`,
  `base_view`, `base_formula`, plus `link.exclusion_path`
  (`docs/base-projection.md`). View-lane only, no wire surface, bytes in no
  fingerprint: they ride their own `base_fold` witness, reported by the
  freshness frame as a SECOND plane (`base_plane` in `--json`, its own banner
  line in human mode).
- **`frontmatter_fault(path, line, error)`** — one row per page whose
  frontmatter block strict YAML refuses (the pinned `yaml_serde`, the `.base`
  parser), or whose root is not a mapping: the 1-based file line the parser
  points at and its own message. The engine's own frontmatter scanner is
  lenient — `description: a: b` and `description: "a: b"` both project `a: b`
  in `frontmatter.value` — so this relation is the only face that tells a page
  a strict reader (Obsidian) drops from one it reads. No row = it parses.
- **`frontmatter_link(src_path, seq, key, target_raw, dest_path, candidates)`**
  — one row per wikilink in a frontmatter value, resolved the way a body link
  is (`wire-contract.md` § A.11). `link` stays body-only.
- **`lock(src_path, seq, object, dest_path, arm, selector, hpath, fingerprint,
  hash)`** — one row per pin in a page's `meridian-lock` block, its object
  resolved the way the walk resolves it and a heading-path selector spelled as
  `section.hpath` (`wire-contract.md` § A.11). A page whose lock block refuses
  to parse has no rows (`mrd check` / `mrd walk` report it grey
  `lock-refused`); colour stays with `mrd walk` / `mrd check`.
- `mrd sql` is **operator convenience**: served from the drawer's append-only
  `sql.duckdb` cache when a cache root resolves (`--rebuild` recreates it),
  else an ephemeral `:memory:` projection of the corpus per query, folding
  post-result for an honest freshness frame. Plain `mrd sql` requires rows
  current at entry. Only `--snapshot` permits a supporting daemon to return
  earlier committed rows during a concurrent rebuild or sync. Check `state`
  and `as_of_fingerprint` before acting on those rows. With `--fresh`, a
  resident answer reports `FRESH_AT_ENTRY` when the corpus moved during the
  call (`wire-contract.md` § A.11). Local lanes retry once and report `RACED`
  if the corpus moves again. Not a peer of `mrd read` /
  `mrd put` / wire `splice`; a cold build is O(corpus) — slow on a large tree,
  by design.

### `mrd repair` — lost-pin repair

A pin has two independent planes: CLAIM (its `fp1.…` fingerprint,
verified against the live target) and RETRIEVAL (its `hash`, a git blob sha).
**A pin is LOST when both are dark**: the target no longer verifies and git no
longer holds the recorded blob, so nothing answers what the pin covered. A red
pin whose blob is still held is ordinary drift, untouched here. Only a pin
minted at an uncommitted file state can be lost (§ `mrd pin`, the
recorded-blob bullet).

- **The walk**: ONE `git log` plus ONE `cat-file --batch` for the whole run,
  never a spawn per pin or commit. Each recorded version of a lost target is
  rebuilt and put to the same `classify_pin` as the walk, `status` and `check`;
  green means those bytes are the pinned content.
- **The grain differs**: the `hash` is the whole FILE's blob, the fingerprint
  covers ONE SECTION, so a commit whose file bytes differ elsewhere can still
  carry the pinned section.
- **The forgery invariant**: repair rewrites the pin's `hash` only; `object`,
  `selector` and `fingerprint` are never touched. A genuinely drifted target
  stays RED after a successful repair (`walk` still reads content-drifted):
  repair restores the RETRIEVAL plane, never the CLAIM verdict.
- **TRUE LOSS** — no version in that path's history carries the pinned content
  — is reported, never auto-fixed: the engine invents no evidence.
- **Jurisdiction**: the ambient root only. A pin naming another root names
  another object store: skipped, count stated.
- **`--dry`** runs the walk, skips the final lock write, never a diff face.
  Progress counts ride stderr, so `--json` stdout stays machine-clean.
- **The write** uses the existing guarded `lock_write` door; the byte-landing
  door census is unchanged.
- **Exit triad:** 0 nothing lost or all repaired (or `--dry` rehearsed) / 1 at
  least one TRUE LOSS / 2 bad invocation or a tool failure.

### `mrd pin` — the attestation verb

`mrd pin` mints a real `meridian-lock` pin through the shared write
choke-point — one flock, one rename (`wire-contract.md` § A.3) — over IPC, like
`mrd put`.

- **Addressing** `PAGE TARGET#SELECTOR`: two positionals, `#` splits on its
  first occurrence. A page-level pin is REFUSED (it would redden every
  dependent).
- **The selector** (CLI host face): a **heading chain**, a **block anchor**
  (`^id`), or a **dewey ordinal** (`1.2`). The machine mint-plane address is
  **segments only** — `{"hpath":[{"h":"Guide"},{"h":"Leader's Guideline"}]}`,
  `{"anchor":"r-000042"}` — never a joined writeable form
  (`Guide/Leader's-Guideline`, `Guide>…`, sanitized slug) as the canonical
  address (`wire-contract.md` §2.1; segments-only law). A dewey ordinal may
  **resolve**, but never as the canonical write address when the lock stores
  path arrays / segment form. Receipts and armed wire facts are normative:
  never paste a display-joined string into a later `put`.
- **The recorded blob is the whole target FILE at pin time, never a
  section-grain blob**; the fingerprint covers the pinned section, and that
  grain split enables § `mrd repair`. A **committed**-state pin is gc-safe: a
  commit reaches its blob, and reachable objects survive `git gc`. Only an
  **uncommitted**-state pin can be LOST — git may prune its unreferenced blob
  past `gc.pruneExpire`. Committing the file is the only durable anchor.
- **`--vibe`** also writes the blob into git's object store
  (`git hash-object -w`), so the pin is retrievable before any commit
  references it; without it the oid is computed read-only. When git cannot
  answer, the retrieval plane carries no entry — never a fabricated sha.
- **`--dry`** rehearses, writes nothing. **`--json`** prints the whole projected
  splice response under a `pin` key; human output: a confirmation line plus the
  minted fingerprint, the anchor, the blob, and the new workspace fingerprint.
- **`--fingerprint TOKEN`**: the § A.3 pin proof — the `fp1.…` content-identity
  token a sections read served for TARGET#SELECTOR. Optional here, always
  verified when supplied: the engine recomputes the live token under the write
  flock; a wrong token refuses `pin_proof_required`, writes nothing, never
  replaces the live claim.
- **No `--actor`**: proof requiredness keys on a daemon-derived session identity
  and a CLI invocation has no session, so the bare `mrd pin` is
  local-operator-trusted and may pin proofless, as `mrd put` bypasses the host's
  authz.
- **Exit triad:** 0 pinned (or `--dry` rehearsed) / 1 refused
  (`pin_proof_required`, `pin_target_missing`, `write_conflict`, an armed gate
  refusal — the engine's verbatim message) / 2 bad invocation (including a down
  daemon).

A wire client's pin through the daemon carries its own proof: the
`fingerprint` that client's sections read served for that selector rides the
pin (wire-contract § A.3). "You cannot attest content that was never in your
context"; the engine keeps no record of the read.

### `mrd pin --retire` — drop one row of a page's lock

`mrd pin --retire PAGE TARGET#SELECTOR [--dry] [--json]` removes the one row
of PAGE's `meridian-lock` whose `object` is TARGET and whose `path` is
SELECTOR, through the same splice as `mrd pin` with `retire: true`
(`wire-contract.md` § A.3, the retire law). SELECTOR is the row's recorded
heading chain (`Title/Old heading`, an occurrence spelled `Dup#2`) or `^id`,
copied from the `§` column of `mrd walk PAGE`; a dewey ordinal refuses. The
target is never read, so a row over a renamed or deleted section retires.
No such row on PAGE exits 1 naming the rows PAGE holds on TARGET. `--json`
prints the projected splice response under a `pin` key; human output names the
retired row and its recorded fingerprint. `--fingerprint` and `--vibe` refuse
beside `--retire`. Exit triad as `mrd pin`.

### `mrd pin --refresh` — re-pin one page's whole lock

`mrd pin --refresh PAGE [--accept] [--dry] [--json]` re-pins every row of
PAGE's `meridian-lock`, one `mrd pin` splice per row, in lock order. It takes
no TARGET — the rows are the input — and plain `mrd pin` is unchanged.

- **Rows in.** PAGE resolves as `mrd pin`'s PAGE does, rooted lane included.
  Its lock is read in-process by the one lock parser; a lock that refuses to
  parse exits 1, nothing written, and a page with no lock has nothing to
  refresh (exit 0). A row's target is its `object` plus `.md` — a cross-root
  `name:rel` object keeps its spelling. A heading `path` becomes hpath
  segments, each read through the R4 occurrence spelling (`"Dup#2"` →
  `n: 2`); a sole `^id` element becomes the anchor. A `path: []` row, a
  `properties` row and a `seq-N` immutable-root row are refused with a
  one-line reason: no door mints or re-pins one. So is a row that repeats an
  earlier row's object and selector: a pin updates the first row under its
  key, so the repeat could never be refreshed.
- **Pass 0 — rehearse, write nothing.** One dry pin per row, carrying the
  row's recorded fingerprint as its § A.3 proof. Passes → `ok`.
  `pin_proof_required` → `drifted`: the target no longer carries the content
  the row attests. A drifted row is rehearsed again proofless, so a refusal
  it would meet at the live pass (an ambiguous heading, a gate) is reported
  now. Any other refusal → `refused`, the engine's message verbatim. A row
  the engine would record under a different key than the row's own — another
  target spelling, or a canonical selector that now carries an occurrence
  ordinal the row lacks — is refused too: re-pinning it would add a second
  row instead of refreshing this one.
  - Any refused row: exit 1, nothing written.
  - A drifted row without `--accept`: exit 1, nothing written. The face lists
    the drifted rows and names the loop: read what changed (`mrd walk PAGE`),
    fix the page where a claim no longer holds, then run
    `mrd pin --refresh PAGE --accept`.
  - `--dry` stops here: exit 0 when clean; under `--accept` a drifted row
    reports `would-accept`.
- **Pass 1 — pin, lock order.** An `ok` row carries its recorded token, which
  the engine verifies again under the write flock. A drifted row (only under
  `--accept`) carries none: the CLI door is local-operator-trusted and pins
  the live bytes, and `--accept` is the operator's statement that they re-read
  them.
- **Pass 2 — the final blob.** A row's `hash` is the target file's blob at
  that row's pin. When a LATER row promoted an anchor into the same target
  file, every earlier row into that file names a blob no later state holds.
  Exactly those rows are pinned again, carrying their pass-1 fingerprint;
  their anchors exist by then, so nothing promotes and every row into one
  target ends on that file's final blob.
- **Output.** One line per row — state, `TARGET#SELECTOR`, the short
  fingerprint — then a summary. States: `ok`, `accepted` (a drifted row pinned
  at its live bytes), `re-pinned` (an `ok` row pinned again in pass 2);
  `drifted` and `refused` when the run stops, `not-run` for the rows after a
  live-pass refusal; `would-accept` under `--dry`.
  `--json`: once PAGE resolves, every leg but a down daemon prints
  `{workspace, page, rows: [{target, selector, state, fingerprint, blob,
  promoted, recorded, reason}], error}` — `selector` is the row's own R4
  selector (`{"path": [...]}` or `{"properties": [...]}`),
  `recorded` the token the row carried before the run, `fingerprint`/`blob`
  what the run minted or rehearsed (`null` on a refused or `not-run` row),
  `reason` the row's refusal text, `error` the message a stopped run prints
  on stderr (`null` when the run did not stop).
- **Exit triad:** 0 every row pinned (or `--dry` clean) / 1 a refused row, a
  drifted row without `--accept`, or a live-pass refusal after a clean
  rehearsal — the face names the rows that landed before it, and a re-run
  after the fix is safe / 2 bad invocation (a TARGET beside `--refresh`,
  `--fingerprint` or `--vibe` with it, a PAGE with no file, a down daemon).

### `mrd rules` — the effective law, shown

`mrd rules [PATH] [--workspace | --user] [--json]` shows the effective rule
set: what governs at PATH. Registration by tag plus id-based override makes
that set a **computed quantity**.

```text
rules at sessions/s1
 workspace /var/…/ws
 user-scope «local-path» (anchor «local-path»)
 armed-set none
 task.review-notify armed=-
 winner sessions/s1/notify.md rev=018b942787febb31 layer=workspace depth=2 kinds=hook
 shadowed notify.md rev=e0dc53f2203c5969 layer=workspace depth=0 kinds=hook
 collide.here REFUSED collision at layer=workspace depth=2 — this id resolves to nothing
 tied sessions/s1/a.md rev=936e2eddf8bdf331 layer=workspace depth=2 kinds=hook
 tied sessions/s1/b.md rev=cefb207bdf220b88 layer=workspace depth=2 kinds=hook
```

Chain lines spell the resolution scope as `layer=… depth=…`, the two fields
`--json` ships, never `scope=` — at this surface `scope` is the armed artifact's
ARM-ROOT column, a directory. A pasted `workspace:0` refuses at parse with a
teaching.

- **The chain is never collapsed.** Per id: the winning page, then every page it
  shadows, in ladder order (`git config --show-origin`). A collided id renders
  `REFUSED` naming every tied page; it resolves to nothing.
- **Scope ladder**, outermost to innermost: user space (rules under the
  `MERIDIAN.md` anchor's scope) → workspace root → folder/session tree.
  Resolution is **narrowed** to PATH's own chain, so a same-id page on a sibling
  chain is no conflict. `--workspace` prints the workspace-root layer alone,
  `--user` the user layer alone.
- **The user layer is bounded by an anchor, deliberately.** Candidates are
  `<user-scope>/rules/**.md`; the user scope is the directory holding the
  resolved `MERIDIAN.md`. No anchor ⇒ an empty user layer that says so, never a
  `$HOME` walk.
- **The `armed-set` header states what is, never the engine's storage.** An
  unarmed workspace reads `armed-set none`, the whole line: it never adds the
  path where an armed set would live. A present or corrupt artifact names its
  path.
- **`armed=` is a separate column**, read from the attested armed set
  (`meridian/armed-rules.md`), joined on `(id, arm root)` narrowed to PATH —
  never on id alone, never recomputed. `-` registered but unarmed · `<mode>`
  armed on the page that governs · `<mode>@<page>` armed on a DIFFERENT page
  (the freeze: arming pins resolution, later discovery never moves it) ·
  `(drifted)`/`(missing)` when the pinned page no longer stands · `UNREADABLE`
  for a corrupt artifact, never "nothing armed".
- **`drift=` is a THIRD column, on EVERY ledger row** — the pinned rev against
  the rev that page reads now, `off` rows included: `-` the join held ·
  `drifted` · `missing` · `off-drifted` · `off-missing`. It rides every row the
  ledger carries (the cells above, the `armed rows counted above …` sections
  below) and no other: `armed=-` gets no drift cell. `--json` adds `pinned_rev`
  and `live_rev` beside the word.
- **`off-drifted` IS NOT A REDNESS AND TRIPS NO GATE.** A *redness* is a
  finding that moves the exit to 1. An `off` row is not armed: no
  `⚠ page-drift` is owed and `redness` stays null on it. So "no
  page-drift marker" means "no ARMED row drifted", never "no row drifted". The
  word is printed; the exit code is not. `mrd rules` exits 0 on an `off-drifted`
  row and 1 on a `drifted` one.
- **`armed=-` names one thing only: nothing governs HERE.** An armed row whose
  arm root does not contain PATH prints instead beneath `armed rows counted
  above whose arm root does NOT contain this path:`, naming its mode, arm root
  and pinned page. The law: **containment is a fact and reddens nothing**,
  **redness is a fault wherever it lives** and is named and counted — so this
  verb and `mrd status` never disagree about one artifact.
- **One resolver, two consumers.** The verb calls `policy`'s own
  `RuleIndex::discover` → `narrowed_to` → `resolve` and
  `ArmedArtifact::verify_at` — the ONE composition of select-then-verify, not
  `select_at` + `verify` at the call site. The elsewhere population is
  `ArmedArtifact::verify_elsewhere_at`, one composed call in `policy`. The CLI
  holds no override law; a test asserts that structurally.
- **Read-only:** arms nothing, mints no receipt, spends no cap. A gate drives
  every view and asserts the workspace's merkle root *and* its whole file tree
  are unchanged afterwards.
- **Exit triad:** 0 clean / 1 a finding (a collision, a refused rule page, a red
  armed row, an unreadable armed set) / 2 bad invocation, or a PATH outside the
  workspace or not on disk. `mrd rules <nearest-existing-ancestor>` answers the
  hypothetical for a folder that does not exist yet.

**Refusal scoping.** Refusals are narrowed exactly like rules. A scoped query
reddens only for **on-chain** refusals — the exact subtree the refused page
would have governed. Every corpus-wide walk (discovery sweep, ARM act, cutover
sweep) reports ALL refusals it encounters, always. `narrowed_to` filters
refusals through the same predicate it filters rules through; no mount
arithmetic lives in the CLI, which prints what `policy` handed it.

- **`RegisterError` carries its own mount scope**, path-derived: `mount_dir`
  needs no frontmatter, so "cannot be answered" applies to the page's
  registration TAG, never to its mount. A refused page answers that mount
  question through the same `mount_dir_of`, `rules/`-parent lift included.
  **One mount law, not two.**
- **Fail-CLOSED on the refusal itself is unchanged:** a page whose frontmatter
  does not parse never registers, from any path. Scoping decides who HEARS about
  a broken rule page, never whether it is enforced.
- **`mrd rules` on meridian-rs itself exits 0**, measured on the real repo by a
  named e2e gate
  (`meridian_rs_itself_is_clean_while_a_refusal_still_reddens_its_own_subtree`)
  with its other half: a refusal reddens its own subtree, and the corpus-wide
  walk names it. The testsuite's malformed schema fixture (`meridian-md refusal
  fixtures`) therefore sits outside the **hash domain** through a declared
  ignore in `meridian/domain.md`, named under `cannot be answered` at exit 0: on
  disk and tested by the schema pack, but not attested content.

**Exclusion consistency.** A *voice* here is a note on stderr naming what a
walk left out. The declined voices `not offered to registration` and `cannot
be answered` enumerate by the projection's own walk law. One shared predicate
(`fs::domain::dot_segment`) spells §12.1 rule 2 for the hash-domain walk, the
link fallback index and this scan alike. A dot-prefixed segment is therefore
never entered, and `mrd rules` can never caveat a path the record projection
refuses to serve. The custom-ignore class stays voiced and exit-neutral.
Findings, and exit 1 with them, are attributable only to served-corpus
conditions: collisions, on-chain refusals, red armed rows, unreadable
in-domain files, an unreadable armed set. The USER rung has no projection to
be consistent with; its dot-declined pages stay named.

**The excluded-population voices.** Each human note on stderr uses one
spelling: full count, `EXCLUDED_SHOWN` sample, remainder clause
(`capped_sample`), pointer at the complete list on that verb's own `--json`. The
cap bounds the prose; it never re-scopes what was excluded.

| voice | population | complete list |
|---|---|---|
| **The domain-excluded note** — `mrd sql`, `mrd walk --down`, `mrd check`, pageless `mrd repair` | walk law (`fs::declined_markdown`, the one `fs::domain::dot_segment` predicate spelling §12.1 rule 2): custom-ignore class only, never a dot-prefixed path. `mrd check` reads that class from its snapshot's own walk (`fs::domain_snapshot_with_excluded`), which lists every markdown file outside the domain once, for this note and for the out-of-domain pin holders alike | `excluded` of bare `mrd links --json` — the complete §12.1 outside-domain enumeration (§4.6) |
| **The `links` face itself** — bare `mrd links` | its own answer's `excluded` key, projected through that same predicate: a dot-segment member leaves the count and the sample | the same `excluded` key, byte-identical |
| **The `mrd retire` human render** | CAP class: `retire` certifies absence, so the population is lawfully COMPLETE, dot paths included, and stays so on `files_excluded` | `files_excluded`; the count stays the full population |
| **The `mrd rules` undecidable line** — `cannot be answered` | CAP class, genuinely UNBOUNDED: `register` refuses on `FrontmatterUnparsed` **before** any tag is read (`policy/src/registration.rs`), so every excluded file with a malformed frontmatter block lands here | `not_offered.undecidable`; `not_offered` carries all three declined populations complete |

Bare `mrd links` never re-derives by a second disk walk (the door/face split);
uncapped voicing of its wire key would put dot paths in the voice and unbounded
prose on stderr. The two `not offered to registration` feeds are
registrar-narrowed (`rule_pages_among`) and bounded by construction, so they are
not capped.

**Registration candidates under a dot directory.** A rules-tagged page with an
`id:` under a dot directory registers as NOTHING. So does every page of a
workspace whose own MERIDIAN.md sits on a dot path: that workspace resolves to
the enclosing root and out of domain. Unvoiced, non-registration reads as
working law — `(no rules in effect)` at exit 0, `mrd arm` refusing with a bare
`resolves to nothing`. So `mrd rules` voices these dot-declined REGISTRATION
CANDIDATES: registrar-narrowed (`rule_pages_among`), enumerated by the
addressable walk through the one dot predicate (`fs::dot_declined_markdown`),
one bounded line, complete list on `not_offered.workspace_dot`. Dot-tree pages
whose frontmatter does not parse join `cannot be answered` instead. The
population is candidates, never "all dot markdown" (the wrong-population
guard), the line is exit-neutral, and the other enumerating faces' voices are
untouched. `mrd arm <ID>` is the other half: an `Unresolved` refusal whose id
a domain-excluded candidate carries names the file and the exclusion reason (a
dot-prefixed path segment / a `meridian/domain.md` ignore rule).

### `mrd check` — does the world still match the pins

`mrd check` asks one question: does the world still match the pins? Its colour
words: **green** is clean, **red** is a claim that fails, **grey** is one the
engine could not check. Both layer-0 planes the core reads are memory-free —
the claim plane (pinned content drift) and the pin plane (pin verdicts and the
anchoring state of every pinned blob) — and both are observed against the
CURRENT tree. `check` answers at-rest truth, writing nothing and minting no
receipt. `status = freshness, check = validity`: this verb answers "what
lies?".

**Where the pin and armed planes are read.** Before attaching a workspace,
`mrd check` checks the running daemon's workspace list (`list`) and rides the
daemon only when the daemon already holds that workspace, so a one-shot check
never registers a second corpus, file watcher, or SQL store in the shared
daemon. On a held workspace, an unscoped `check` whose staged
interval does not diverge from the worktree — `--commit-gate` and armed query
checks included — takes its pin rows from the resident daemon's `pins` door
(`wire-contract.md` § A.13) and runs any firing armed queries through the
resident daemon's `sql` door (`wire-contract.md` § A.11, default entry-current
lane), building no corpus in its own process; the daemon re-observes the root
on disk before it answers, so both planes describe the current tree. The gate
may ride `pins` because that observation never trusts a stat alone: a file
whose mtime or ctime sits inside the racy window of the daemon's last look is
re-read by bytes (`wire-contract.md` § A.13, Freshness). On the `sql` door,
`check` verifies `_meridian_view.base_fold` is present (and fails closed if
absent or if the daemon reports `base_complete: false`) and refuses any
non-entry-current state word, so a failed base walk or lagging snapshot cannot
produce a false pass. The anchoring questions are still asked of git by the
CLI. An unscoped `check` whose staged interval diverges from the worktree, any
`check` on a workspace not already held by the running daemon, or any `check`
when no daemon serves (or whose daemon lacks `sql` when armed queries fire),
builds the corpus in its own process.

**Path-scoped `mrd check [--staged] [--commit-gate] -- PATH…` stays bounded.**
When `check` names one or more non-root workspace paths (`-- PATH…`), the pin
plane parses no page but the holders and the pages their pins can name, and
never enters the `.build` gate — whether a daemon is warm, warming, or absent.
It lists a root's page names only for a target that is not a served page at its
exact path, and only where no daemon that holds the root answers (below).
It reads only the holder markdown file(s) under `PATH…` (descending into nested
directories including nested git checkouts, and refusing exit 2 if any named
file or directory cannot be read — except outside the hash domain, where an
unreadable page or directory is skipped as the whole check skips it; a named
path that is gone, or whose directory is now a file, is a deleted page), checks
staged divergence only when `--staged` (or `--commit-gate`) is asked and only
for those holders and their direct pin targets, parses only those holders and
the direct target pages they pin (ambient and bound mounted roots; a target
reached through a symlink below its root is absent, as the corpus walk leaves
it out), voices the enumerator-clause note for any declined out-of-domain
holders under `PATH…`, and scopes both the pin findings and the git
blob-anchoring questions to holders under `PATH…` (matching how `-- PATH…`
scopes pin rows across every lane). Without `--commit-gate`, any firing armed
queries run through the resident daemon's `sql` door (§ A.11, entry-current)
when the daemon already holds the workspace so whole-corpus rules and controls
are judged truthfully without building a corpus in the CLI process. In a git
worktree the daemon does not hold, they run through the daemon's held checkout
of the same repository (`sql_worktree`, `wire-contract.md` § A.11.1), which
reads the worktree, answers from its own projection with the differing pages
laid over it, and registers nothing. Retry-class refusals of `sql_worktree` (`corpus_warming`, `lock_timeout`,
`workspace_busy`, `corpus_race`) are waited out within their bound
(`corpus_warming` polls cheaply up to the wedge cap; busy refusals after the
worktree read take few retries) rather than starting a whole-corpus build
beside a warming or busy daemon. When neither serves — silently when there is no held checkout, no daemon, or
the worktree differs by more than the op's bound, and otherwise named in one
stderr line (a refused, build-skewed, or lost greeting, a missing
`sql_worktree` cap, or a non-retry refusal, spent retry bound, held-store
memory refusal, or lost answer of `sql_worktree`) — the check falls back to the
in-process corpus build
so corpus-wide rules never answer falsely from a partial tree and the held
checkout's own fault never fails a worktree's check. A pin target that is not a served page at its
exact path (in the worktree, or in the index under `--staged`) is resolved by
the resolver's own rules — path tail, basename, then frontmatter alias — over
every page name of its root, tracked or not, and only the pages that can answer
the spelling are parsed. The names, and the pages that declare an alias, come
from the `sql` door of a running daemon that already holds that root and runs
this client's build; each question has 5 s to answer. Without that answer the
hash-domain walk lists the names, and an alias no path answers is looked for in
the frontmatter of every page (phase `check.resolve.walk`); no page body is
read. Under `--staged` the index adds and removes its own names: git lists the
diverged paths once, and one `git cat-file --batch` reads the blobs of the
candidates alone, or of every diverged page when the question is an alias. So a
moved, untracked, case-folded or aliased target takes the verdict the whole
check gives it, and a deleted one refuses `red target-missing`. A target
spelled with an empty, `.` or `..` segment names no page of any corpus, as in
the whole check. Only a spelling more than 16 pages
answer, a mounted root whose hash domain or pages cannot be read, or `PATH…`
expanding to more than 64 holders falls back to the standard daemon-or-in-process lane —
and under `--commit-gate -- PATH…` that fallback keeps the 60 s scoped
wall-clock bound armed (never relaxing to unbounded) and names the fallback
reason on stderr (`MRD_CHECK_TIMEOUT_SECS=0` disables the bound when
requested). The unscoped commit fence (`mrd check --commit-gate` with no `--
PATH…`) stays whole-commit and is not bounded by this fast path.
On the anchoring plane, `HEAD:<path>` (`git ls-tree -r -z HEAD -- <paths>` when
small) and live blob checks settle committed and live-matching blobs before any
history is asked: worktree passes and mounted foreign roots hash files on disk
(`git hash-object` / unchanged index oids), while staged passes (`--staged` /
`--commit-gate`) check ambient holders and targets against their stage-0 git
index entries (`git ls-files --full-name -s -z`) on both the claim plane and the
anchoring plane. An unstaged disk edit neither refuses a staged target nor passes
an unstaged or untracked one: holders absent from the active `GIT_INDEX_FILE`
(untracked WIP files or newly staged files omitted from a `git commit --
<pathspec>` temporary index) never gate unrelated commits, never count toward
`--require-pins`, and never enter staged anchoring totals; an in-domain ambient
target absent from the active `GIT_INDEX_FILE` colors `red file-not-found` on
the staged claim plane even when an identical blob oid already exists in git
history. Mounted foreign roots reuse their worktree anchoring reading across
both intervals whenever their object set is unchanged. A blob its live file
still hashes to is `pending-anchor`, not `anchored`, also where an older commit
holds it: neither is a finding, and nothing was asked.

**One-at-a-time slot and session-lifetime guard.** `mrd check` takes a
non-blocking exclusive `flock` before doing corpus or git work, so two checks
never run at once on one host: `MRD_CHECK_LOCK` when set; else
`$HOME/.local/share/ucc/work/fleet-mutex/mrd-nyc1.lock` when that file exists
on disk and neither `XDG_CACHE_HOME` nor `MERIDIAN_CACHE_ROOT` overrides the
cache root; else `<socket-stem>.check.lock` beside the daemon socket (per cache
root, so every host and isolated sandbox gets its own slot automatically). When
a caller wrapper already holds that lock for `mrd check` (e.g. `flock <lock>
mrd check …` — detected via an inherited locked fd or an ancestor PID in
`/proc/locks`, or `MRD_CHECK_SLOT_HELD=1` on non-Linux hosts), `check`
proceeds without conflicting on its own caller's slot. When another unrelated
process holds the slot, `check` refuses `busy` (exit **75**, `EX_TEMPFAIL` —
distinct from exit 2 bad invocation) and exits immediately without queuing.
`mrd check` never detaches (`setsid`/`nohup`): it dies with its caller — on
`SIGHUP`/`SIGTERM`/`SIGINT`, parent or ancestor-chain death up to the session
leader (including `ssh … bash -s` wrapped in `timeout`, `flock`, or subshells),
stdout pipe hangup, or its wall-clock bound (`MRD_CHECK_TIMEOUT_SECS`; default
60 s for `--commit-gate -- PATH…` including any fallback, unbounded by default
for unscoped or non-gate checks, and `0` disables the bound) — terminating any
descendant processes it spawned before exit. On Linux, `PR_SET_PDEATHSIG` on
child `git` processes is enabled only while `mrd check` is armed (off in the
resident daemon so multi-GiB daemons keep `posix_spawn`). Deliberately
backgrounded callers (such as an asynchronous `pre-push` hook) opt out of the
ancestor/pipe check explicitly with `MRD_CHECK_ALLOW_DETACH=1` or by detaching
with `setsid` before invoking `mrd check`.

**Write history is not assessed: the engine keeps no memory.** History is pinned
to git at lock, and anything between locks is not history. So chain continuity
and last-receipt-vs-live are **not checked here at all: not grey, NOT
CHECKED**. Green means the world still matches the pins, never how it got
there. Every face carries the `write_history: not-assessed` disclosure, naming
that narrowing and pointing at git. The disclosure states the narrowed claim,
never the engine's mechanism.

**The interval this verb spans.** The `worktree` interval — the bytes on disk
— is always assessed. `--staged` adds the interval a commit records: git
commits the INDEX, `domain_snapshot` reads the worktree, so when the index
carries more, the staged bytes are assessed in a second pass. The exit is
worst-of across both intervals: the worse answer decides. Every refusal names
its interval. The interval line states the case: `coincides` (the index adds
nothing, so the one pass IS a commit's interval), `diverges` (N paths differ,
assessed separately), `no-repository`, or — asked but unreadable —
`grey(cannot-assess)`, which fails closed on exit 1. Under `--commit-gate`, if
the commit's staged paths (index against `HEAD`) include `meridian/domain.md`
or `mdfs_config.yaml` (`wire-contract.md` §12.1), the gate exits 0 before
loading the worktree domain or taking the check slot, printing `this commit
changes the hash domain: staged check not run, run mrd check after it` on
stderr (and the minimal `--json` object below); bare `mrd check --staged` runs
normally.

**The exit triad stays closed** (0 green / 1 finding / 2 bad invocation): grey
rides leg 1 — a grey pin or an unaskable object store refuses
`grey(cannot-assess)` — because unknown is not clean. The reason is a separate
fact and lives in the output.

#### The findings enumeration is COMPLETE, never worst-of

The refusal on stderr is a numbered list — `check refuses (<interval>) — N
findings:` — read as the fix-list. **It carries every finding the refusing
interval holds, red AND grey, in worst-of ORDER but never worst-of SELECTION.**
Grey findings sort after red ones and keep their own reason word; the count is
the count of everything listed. A greyless list would read as clean once the
reds are fixed, while the same grey alone WOULD be the one-finding list.

#### Two independent axes: WHICH BYTES, and WHICH QUESTION

`mrd check [--core] [--staged] [--commit-gate [--require-pins]] [--json]`.

**`--staged` picks the interval.** Forge a pinned section, `git add` it, restore
the governed bytes to the worktree, and an unscoped check answers green over
bytes no commit would record. The interval is the pin plane's: armed queries
read the worktree under either flag (`armed-plane.md` § Part A3), and the
`armed:` line says so beside a staged interval.

**`--commit-gate` picks the question, and implies `--staged`.** It narrows the
exit to ONE interval — the one a commit records — and gates on the pin plane
alone. A pin is a claim about the bytes committed, not about any history.
The passing word is **`pins-hold`**: it names the plane that answered, never
write history. The gate re-reads the index's pin plane at every commit. **This
is why the emitted fence body runs `mrd check --commit-gate` and not `mrd check
--staged`.**

**`--require-pins` tightens the gate, opt-in.** A corpus that declares no pin
PASSES the gate by default: over zero pins the question is vacuously true.
`--require-pins` makes no coverage refuse in the exit code, under its own word
(`no-pin-coverage`, never grey's). A grey pin or an unaskable object store fails
CLOSED either way.

| | gates the exit | reads |
|---|---|---|
| unscoped | worst-of across every interval assessed | claim drift + the pin plane, per interval |
| `--commit-gate` | ONE interval — the one a commit records | the pin plane alone over those bytes |

**The pin population is the pins the workspace DECLARES, not the hash domain.**
`mrd pin` admits a holder page the hash domain excludes — a dot-segment path, a
`meridian/domain.md` ignore rule — and mints the pin at exit 0. The pin plane
therefore reads its rows from **every markdown page under the root**, not only
from the hashed corpus: exclusion removes a page from HASHING, not from
claim-making. Otherwise `--commit-gate` would assert *every pin in the interval
holds* over a population it silently narrowed, and answer GREEN over a drifted
pin.

⚠️ **The narrowing is a property of EXCLUSION, not of dot segments** — the
custom ignore list reproduces it identically.

**What does NOT change is the target's color.** The hash domain still gates
HASHING and never addressing: a pin whose TARGET the domain excludes stays
`grey(outside-hash-domain)`, reported and never gated
(`wire-contract.md` §12.1, verdict-plane clause). Holder and target are
independent axes: widening pin SOURCES never widens the corpus that resolves
pin TARGETS; the excluded holder's bytes never enter the merkle root.

**No permanence, because no memory.** Nothing looks backward: no standing break
is printed, no verdict is carried forward from an older run, and a gated pass
claims nothing about a record — the word is `pins-hold`.

**The declared blind spot.** Pin rows held by domain-excluded pages are read at
their WORKTREE bytes for both intervals. So if a holder is both
domain-excluded AND staged-modified, a pin row added or removed in the index
alone goes unseen.

**The `--json` face.** Each interval emits `{workspace, red, write_history,
core: {drifted_claims}, pins}`; the top-level `red` is worst-of across
intervals, and the `interval` block carries the `state`, `spans_the_commit`, the
`diverged_paths`, and the nested staged answer. The `commit_gate` key is present
ONLY when the scoped question was asked — `{gated_interval, permits, verdict,
detail, gated_planes: ["pins"], write_history, pin_coverage, require_pins}` — an
absent field reads as "not checked", where a `null` would assert a read that
never happened. When `--commit-gate` skips a domain-changing commit (§12.1),
`--json` emits `{"domain_changed": true, "checked": false, "notice": "this
commit changes the hash domain: staged check not run, run mrd check after it"}`
and omits every unchecked field. When that pre-check cannot ask git (for
example, a corrupt or unreadable `HEAD` ref), `--json` emits `{"checked":
false, "reason": "..."}` and exits 1. A top-level `fence` block reports the
checkout's commit-fence coverage — the git hooks of § `mrd skill hook` — on
every checked run.

**The `fence:` line** is a proposition about the local checkout's configuration,
not the corpus, and never touches the exit code: `$GIT_DIR/hooks` is never a
tracked path, so fence coverage is per-checkout and opt-in — a fresh clone being
unfenced is a supported state.

### The composed status line

`mrd status` renders five orthogonal axes on one line, worst-of WITHIN each axis
and never across them:

```
pin green · lock none · anchor at-tip (anchor as-known) · armed off · vibe-debt 0 blobs (0 bytes)
```

| axis | answers | values |
|---|---|---|
| `pin` | armed-set evidence drift: each armed row's live PAGE rev against the `rev` its armed-rules row attested (PAGE rev uniformly, `armed-plane.md` §4) | `green` · `red content-drifted` |
| `lock` | every `meridian-lock` pin's FINGERPRINT verdict, rolled up | `none` · `<color> [N pins]` · `unreadable (<why>)` |
| `anchor` | how current the working copy is against origin's tip, and how that tip is known | `at-tip` / `behind`, qualified by `anchor as-known` |
| `armed` | whether armed law refuses this change | `off` · `warn` · `block` · `armed` (hook mode) |
| `vibe-debt` | how much of the retrieval plane is held by this machine alone | `N blobs (M bytes)` · `unknown (<why>)` |

**`lock` is orthogonal to `pin` and neither subsumes the other.** The `lock`
roll-up is worst-of **red > grey > green** — grey above green, so no
unverifiable pin hides inside a green fleet.

**A green `lock` axis does NOT imply the tree is current. Currency lives on the
`anchor` axis.** A pin verdict is per-pin and content-addressed; currency is a
repository-level fact, never folded into the pin tone.

**`vibe-debt` is a meter, never a gate.** It counts the lock-referenced blobs git
HAS but no commit reaches — the `pending-anchor` population, the window residual
G1 leaves open (`gc.pruneExpire`, git default two weeks). Blobs absent from the
object database (`never-anchored`, pruned or freshly cloned) are NOT counted.
Debt never enters the findings verdict and never refuses a write; zero renders
(`0 blobs (0 bytes)`).

**How "a commit reaches it" is asked** — the same answer for `vibe-debt` and
`mrd check`'s anchoring plane, priced by what changed, never by the history:

- **The anchoring refs are every ref except git-annex's, plus every worktree's `HEAD`.**
  `git rev-parse --all` minus `refs/heads/git-annex`, `refs/heads/synced/git-annex`,
  `refs/remotes/*/git-annex`, `refs/remotes/*/synced/git-annex` and
  `refs/annex/*`, together with the `HEAD` commit of each worktree from
  `git worktree list --porcelain -z` (so a detached worktree's history stays
  anchored). Those annex branches hold location logs, never a pinned
  markdown file, and on a sessions root they carry about 40% of all objects.
- **`HEAD:<path>` first (`mrd check` and `vibe-debt`).** A pin whose file at `HEAD` is the
  pinned blob is anchored; one `git ls-tree -r HEAD`, read against the pinned
  paths, answers every pin — a whole-tree listing costs less than a tree descent
  per pin.
  Only the pins it does not settle reach the reachable set (and `vibe-debt`
  skips absent blobs too, since only a present blob can be `pending-anchor`).
- **The base is asked first, and cached per repository.** The base is the
  branch `refs/remotes/origin/HEAD` names, else the one checked out.
  `<git common dir>/meridian/reach-v3.bin` holds one or more of its commits and
  the sorted ids of every object they reach. It is good while the anchoring refs
  still reach those commits, whichever other branches come and go; otherwise, and
  where the base no longer reaches them (a rewritten base, another branch checked
  out), it is built anew. A blob it holds is answered from it, and no
  history is walked. Shallow clones bypass the persistent cache and remove any
  pre-existing `reach-v3.bin` / `reach-v2.bin` so a later `--unshallow` or
  `--deepen` is never poisoned by a truncated tip; the `v3` format also versions
  out any shallow `reach-v2.bin` written before shallow detection existed.
- **The other refs are walked only for a blob the cache does not hold**, once
  for all such blobs of a check: a streaming `git rev-list --objects <refs>
  ^<cached commits>` that exits early as soon as every asked blob is found,
  which also covers the base's newest commits. This part is never written.
- **Before a cache that has to be built, or to move by more than 1,000 commits,
  the asked pages' own history**: one
  `git log --all --raw -- <pages>` over the anchoring refs, stopped after 5 s.
  A blob it names is reached; what it names before the stop counts. Above 64
  pages it is not asked.
- **The cache moves forward in pieces.** Such a question finds the base 250
  commits or more past the cache, or no cache: the base's history from there is
  walked first, oldest commits first, 250 commits a piece, four pieces beside
  each other. What is done is written after the first round, then at most every
  10 s, and at the end, so a process stopped part-way — a gate at its
  wall-clock bound — leaves its work and the next one goes on from it. One
  process does this at a time under an
  exclusive lock on `reach-v3.lock` beside the cache: under the lock it sweeps
  any leftover `reach-v3.bin.*.tmp` (and legacy `reach-v2.bin.*.tmp`) from a
  killed writer, re-reads the anchoring tips and base, and leaves a cache whose
  tips already reach the base untouched. Other callers follow an active
  builder's checkpoints on `reach-v3.bin` (settling early as soon as a
  checkpoint covers the asked blobs, or taking over if the builder exits) and
  only degrade to a read-only streaming walk if the lock holder makes no cache
  progress for `2 * write_every + lock_wait` (22 s) or the cache directory is
  unwritable — preventing duplicate full-history walk stampedes without blocking
  indefinitely behind a stuck holder. An unwritable cache costs speed, never the
  answer.
- **Every walk passes `--use-bitmap-index`.** A repository that carries a
  reachability bitmap answers from it; one without (a partial clone cannot
  build one) walks as before.
- **The orphan check spawns no git per file.** For every pin that is not
  `anchored`, `mrd check` asks what the target hashes to in the assessed
  interval. On the worktree interval and for mounted foreign roots, a file the
  index holds unchanged answers with its index entry: stage 0, neither
  assume-unchanged nor skip-worktree, and not listed by `git diff-files`
  (`ls-files -s -v` and `diff-files`, one child each); every other file —
  changed, flagged, untracked — is hashed by one
  `git hash-object --stdin-paths`, each path through its own filters, and a path
  that child cannot take (no file there, a newline in the name) is asked alone,
  so its finding names why. On the staged interval (`--staged` / `--commit-gate`),
  ambient targets of holders present in the active `GIT_INDEX_FILE` answer from
  their stage-0 git index entry (`git ls-files --full-name -s -z`, keeping holder
  and target membership symmetric), so committing the index anchors a blob if and
  only if the index carries that blob; when tracked paths coincide on disk but
  index anchoring diverges (e.g. a staged holder pins an untracked target), the
  check promotes that reading to the `staged` interval rather than mutating the
  `worktree` report.
- **The anchoring questions never fetch.** The `HEAD` lookup reads tree objects
  only, and the presence query runs with `GIT_NO_LAZY_FETCH=1`: in a partial
  clone an absent object answers `missing` from the local object database, and
  is never asked of the promisor remote. An older git (2.39 measured) dies
  instead of answering `missing` when the absent object is one a promisor pack
  promises; the presence query reads that refusal as absent and asks the rest
  again. A blob the clone's filter left out is still
  `anchored` when a commit reaches it — reachability decides, presence only
  splits `pending-anchor` from `never-anchored`.

`--json` always-emits both axes: with no pins, `composed.lock.pins` is `0` and
`composed.lock.color` is `null`, never an absent field.

#### The residency line

Bare `status` sends the resident daemon one request, `pins`
(`wire-contract.md` § A.13), for its lock planes — the `lock` axis and
`vibe-debt` — and builds the corpus in its own process only when no daemon
serves the workspace; the git questions those planes ask stay in the CLI.
Resolving an unanchored tree may also ask a running daemon for a registered
ancestor (§ The resolution ladder), as every verb does. `mrd status --residency` is a separate reading: it resolves
no workspace, builds no corpus and prints the running daemon's residency
controller report and kernel file watcher state (`node-rev-merkle-spec.md` §6.4, the report's
door), in bytes. The report is machine-wide, and the summary's corpus build and
object scan take minutes on a large root (a sessions root of 130k pages), which
the reading would otherwise wait behind; `--cwd` with `--residency` is a bad
invocation (exit 2).

```
mrd status --residency
```

prints

```
  residency: floor 388972 / limit 2147483648 · bodies 1048576 / cap 268435456 · pinned 0 · reserved 0 · overage 0 · floor-overage 0 · peak-overruns 0 (shortfall 0) · sql-escalations 2 (largest 268435456, last 2026-10-08T05:12:03Z) · sql-refused 0
  watcher: running (2 workspaces, 225000 watches)
```

When `body_cap` is `0` (disabled, or omitted by an older daemon), `/ cap <bytes>` is omitted from the `bodies` segment. The last two fields are the SQL caches' append escalations
(`node-rev-merkle-spec.md` §6.4, the SQL memory policy): `sql-escalations`
counts the steps that raised a cache's limit past L, each under its own
reservation under a host, with the largest raise past L in bytes and the UTC
time of the last step (the parenthesis is absent before the first);
`sql-refused` counts the appends still refused for memory, because the
controller refused a step's reservation or the append was refused at B/2.
An append that starts at its cache's rung (§6.4: the limit the last
escalated append succeeded under) was refused nothing and counts in neither.
Both count since the daemon started, with a host or without one. A daemon
that answers the request without them (a build before escalation, or one
that cannot read the machine's memory) leaves both fields off the line.

The `watcher:` line follows `residency:` whenever the daemon reports its
watcher table (with a host or without one; omitted when no daemon answers or
when an older daemon leaves `watchers` off the response):

- Healthy with live watchers: `  watcher: running (<N> workspaces, <M> watches)` (singular `1 workspace`, `1 watch`; `, <M> watches` omitted on backends without per-directory watch counts, such as macOS FSEvents).
- No workspaces warmed yet: `  watcher: idle (0 workspaces)`.
- Any workspace whose watcher start failed, whose live inotify watcher has unwatched/incomplete directories (e.g. post-start watch limit reached), or whose workspace root was replaced under its watch: `  watcher: DEGRADED (<D> degraded[, <R> running][, <M> watches]) · <workspace>: <cause>` (multiple degraded workspaces joined with `; `).

It asks with one `residency` admin request under the liveness probe's cap —
about two seconds once the daemon accepts the connection, up to four when it
accepts and answers nothing; the connect itself has no cap, as for every
registry client request, so a daemon whose accept queue is full holds it —
and never starts a daemon. When no daemon answers in time the line is
`residency: no daemon answers`; when the daemon has no residency host
(`MRD_RESIDENCY_HOST_BYTES=0`, or unset where physical memory cannot be read) it is `residency: the daemon has no
residency host`, followed by the two escalation fields when the daemon
answers them (and the `watcher:` line when reported):

```
  residency: the daemon has no residency host · sql-escalations 0 · sql-refused 0
  watcher: running (1 workspace, 42 watches)
```

When the daemon answers `unknown_op` (an older build, the
window after an upgrade while the old daemon still runs), the line is `residency: the
daemon does not know the residency request (older build)`. Under `--json` the
document is one key, `residency`: `{"state": "report" | "no-host" |
"older-daemon" | "no-daemon", "report": <the report object> | null,
"sql_escalations": {"steps", "largest", "last_unix_secs", "refused"} | null,
"watchers": {"state": "running" | "degraded" | "idle", "running": <n>,
"degraded": <n>, "watches": <total | null>, "workspaces": [{"workspace",
"state", "watches", "cause"}]} | null}`,
`last_unix_secs` `null` before the first step, `sql_escalations` `null`
where the line leaves the two fields off, and `watchers` `null` when no
daemon answers or an older daemon omits the table; bare `status --json` has no such key. The report is a
reading: `status --residency` exits 0 whatever it reads. A patrol runs
`mrd status --residency` (or `mrd status --residency --json` checking
`.residency.watchers.state`) without parsing the registry log.

#### The exit reads the ARMED PLANE ONLY — every other axis is a reading (R12)

`status`'s exit-1 leg is narrow:

| axis | moves the exit | |
|---|---|---|
| the ARMED plane — an armed rule drifted, or the armed-rules artifact faulted | **yes** ⇒ exit 1 | the `pin` axis and the `rules:` line (`armed-rules` names the artifact, not the report's voice) |
| `lock` | **no** — `red …`, `grey …` and `unreadable (<why>)` all exit 0 | a READING, not a gate |
| `anchor` | no | freshness, and `status` cannot fetch |
| `vibe-debt` | no | a meter, never a gate (above) |

**This is R12, and it is design, not debt**, asserted by name in
`crates/mrd/tests/u14_check_pin_plane.rs`,
`crates/mrd/tests/u13_per_root_anchoring.rs` (five exit-0 arms across four
`#[test]` fns; four of them name `R12`) and `crates/mrd/tests/status_e2e.rs`
(debt is not a finding).

**So `mrd status || alarm` does NOT fire on attestation drift. The fail-closed
door is `mrd check`**, whose exit triad answers red-or-grey and whose grey leg
fails closed. Read the lock verdict from the composed line, not the exit: red,
grey and lock-refused produce none.

Output is JSON under `--json`, a human table otherwise; exit codes are 0 clean /
1 findings (the armed plane, per the table) / 2 tool failure. The workspace it
ran over is printed with the tier that answered — `status <root> (git-root)` —
and `--json` carries the same word as `source`.

### The resolution ladder — three rungs, and every answer names itself

How one invocation decides which directory is its workspace, and how every
answer names the rung that gave it.

`workspace::resolve` has **three** rungs and no marker tier. **A
`.meridian.toml` or `.meridian.yaml` sitting in a tree is inert** — no code path
in this engine reads either file: it anchors nothing, grants no `[run.caps]`,
changes no answer below.

| Tier | What it answers | How |
|---|---|---|
| `env-override` | the environment named the root | `MERIDIAN_WORKSPACE`, **only when the caller named no path** |
| `git-root` | where the version-control boundary is | the **nearest** ancestor `.git` (directory or worktree pointer file) |
| `cwd-default` | nothing — a convenience default | the canonical cwd |

**An explicitly NAMED path outranks the override.** `workspace::resolve` takes a
`workspace::Base`: `Named(p)` when the operator typed the path on this
invocation (`mrd unregister PATH`, `mrd resolve PATH`, `mrd init PATH`, `mrd
status --cwd PATH`, `mrd sql --cwd PATH`), else `Cwd(p)`. Rung 1 answers only
for `Cwd`, so a named path resolves by `.git` walk or cwd-default; otherwise
`MERIDIAN_WORKSPACE=victim mrd unregister target` would remove VICTIM. The gate
lives in the shared resolver, not per verb.

**Every resolution states which tier answered and which root it named**,
enforced by the type: `Answer` has no public path field, `root` returns `None`
on `cwd-default`, and reaching the defaulted path takes `root_or_cwd`. `mrd
resolve` (`source:` plus the path), `mrd status` (header line) and `mrd init`
(for the directory it declared) print both; so does a refusal —
`page not found: <ref> (workspace <root>, source: env-override)`, same form for
`git-root`. A `cwd-default` miss stays bare: `root` is `None` there.

An answered rung opens the hashed drawer directly. A `cwd-default` tree adopts
a running daemon's registered ancestor if one answers, else degrades to an
ephemeral, per-invocation store that writes nothing; it is never silently
registered. The adopted daemon may be a different build. Adoption exchanges
only a registration record; content then rides a v3 connection, where the
socket law (`docs/wire-contract.md` §A.3) compares `hello.identity.build` at
connect and refuses across builds. So the CLI prints the **refinement**, not
the tier: `daemon-adopted` or `ephemeral`, each naming the root beside it and
implying `cwd-default`. The four words `env-override` / `git-root` /
`daemon-adopted` / `ephemeral` strictly refine the three tiers.

**A root's `MERIDIAN.md` self-declaration is NOT a rung.** `crates/config` reads
it (mount binding, and `crates/run`'s `run.caps.*` / `run.timeout_secs`); the
ladder never does, because existence-only detection cannot tell a
`meridian-root` declaration from a `meridian-config`. So `mrd init` below a git
root declares that directory a root **and still resolves to the git root**. It
says so, and names the two ways to change the answer: `MERIDIAN_WORKSPACE`, or
addressing the root by name through the mount table. Registering the tree with
the daemon also carves a sub-root.

### The in-process build gate — one whole-corpus build at a time

A verb that builds a whole corpus in its own process — the daemonless lanes of
`walk`, `links`, `sql`, `status` and `check`, the two `check` readings no
daemon can answer (a staged interval that diverges from the worktree, and the
armed plane's queries: `wire-contract.md` § A.13), and `repair`, `retire` and
`test --corpus`, which always build one — first takes an exclusive `flock` on the
directory `<socket-stem>.build/` beside the daemon's socket, and holds it until
the process exits. A second such process waits for the first and says so on
stderr:

```
mrd: another mrd is building a corpus in its own process; waiting for it — one in-process build runs at a time per cache root (/run/user/1000/mrd/8b3ea6d90c5d.build).
```

So the machine holds one in-process corpus per cache root however many callers
arrive together; without the gate each caller holds its own (§ A.10 of
`wire-contract.md` carries the measured cost of one). The mounted roots a verb
builds for its cross-root pins and links ride the same hold. A daemon-served
answer takes no gate, and neither does a process whose cache root does not
resolve. The wait is phase `build.gate` under `MRD_TIMING`.

### `mrd skill hook` — the commit fence, as a DOCUMENT

`mrd skill hook` prints one markdown document to stdout and does nothing else:
no file written, no git directory read, no workspace resolved. **The markdown IS
the contract** — what to place, where, when to refuse to place it, how to verify
— and the agent reading it does the placing. Exits 0 (document written) or 2
(bad invocation). There is no `--json` face and **no install verb** (`mrd
hook` is not a subcommand): the rules are prose. Only what cannot be prose is
code — reading disk bytes to say what generation stands there, as `mrd check`'s
`fence:` line.

What the document rules:

- **The door set is three:** `pre-commit`, `pre-merge-commit` and
  `pre-applypatch` are every hook git dispatches for a commit it builds from a
  prepared index, so **one body serves them all**. A set of one let `git merge`
  and `git am` land commits past it.
- **Placed per `$GIT_COMMON_DIR`, not per worktree.** N linked worktrees are N
  meridian workspaces sharing ONE `hooks/` directory. So the fence is written
  once, bakes in no path, and reads the committing worktree from git's working
  directory at run time. Per `--git-dir`, git runs one of N files; per worktree
  top-level overwrites one file N times. The `chmod +x` is part of placing it —
  git silently skips a hook it cannot execute.
- **The body runs `mrd check --commit-gate`** and rejects on its exit, holding
  **zero markdown semantics**: no selector parsed, no rev read, no color word
  spelled, refusal's legal home engine-side.
  `crates/mrd/tests/skill_hook_emit.rs` asserts that over the emitted bytes.
- **Three commit-creating paths stay open:** `git cherry-pick`, `git revert` and
  `git rebase` replay dispatch no veto-capable hook that can read the index. The
  guarantee is *no out-of-band write reaches history through `commit`, `merge`,
  or `am`* — **not** *no drift reaches history*; there, read-time `mrd check` is
  the only guarantee.
- **Coverage is per checkout and opt-in, permanently.** `$GIT_DIR/hooks` is
  never a tracked path, so no clone carries the fence; a global
  `init.templateDir` is refused because it would fence every unrelated
  repository the operator clones or inits. An unfenced fresh clone is a
  supported state, and `mrd check` says so unasked.
- **Escapes at commit time**, both named in every refusal the fence prints:
  `MRD_HOOK_FORCE=1 git commit …` (the fence's `--force`) and git's own
  `git commit --no-verify`.

`MRD_HOOK_FORCE` is parsed, never merely tested for non-emptiness:

| `MRD_HOOK_FORCE` (trimmed, any case) | Verdict |
|---|---|
| `1` `true` `yes` `on` | **bypass**, printed on stderr with the value, stating that nothing was checked |
| `0` `false` `no` `off`, empty, whitespace, unset | **fence normally**, silently |
| anything else | **refuse the commit**, exit 1, naming the value it could not parse |

The fence declares its generation on line 2 as `# mrd-hook-fence <n>`; the
engine parses it and compares with its own, a three-valued relation. The
emitter's design tests hold that line and `crates/mrd/src/hook.rs`'s
`FENCE_VERSION` to each other, so a body change without a bump fails in CI.

| `mrd check` fence state | Meaning | Remedy |
|---|---|---|
| `installed` | every door carries this engine's fence | — |
| `installed-partial` | some doors unfenced | place the body at the rest |
| `installed-superseded` | the fence is older than this engine emits | re-place from `mrd skill hook` |
| `installed-ahead` | **the fence is NEWER than the engine answering** | put the current engine first on PATH — **do NOT re-place**, which would downgrade the fence |
| `installed-unversioned` | marker present, generation undeclarable | refuse rather than guess |
| `foreign-hook` | a door carries a file this engine did not write | move or remove it |

The document tells its reader to refuse the last three states above, and four
placements:

- a submodule — its hooks live at `<super>/.git/modules/<name>/hooks`, which
  this engine does not compute;
- a set `core.hooksPath` — git runs hooks from there, and if that path already
  carries a `pre-commit`, writing there would write into another checkout's
  hook directory;
- a workspace root that is not the worktree top-level;
- a root that is not a git repository at all — a supported workspace state with
  nowhere to put a hook, not a fault.

At commit time the fence **fails closed**. `mrd` absent from `PATH` refuses,
naming both escapes and how to delete the file. An `mrd` predating
`--commit-gate` exits 2; the body then refuses, naming the skew and the
commands that decide it — never a fallback to a check that reads the wrong
bytes.

**Verify with `mrd check`.** Its `fence:` line carries the set's word, the count
of doors carrying the marker, and a teaching; `fence doors:` names each door
with its own word. Under `--json` the same reading is the `fence` object with
`doors[]`, `fenced_doors`, `total_doors`, `engine_version` and
`gates_the_exit: false`. **That line never moves the exit code**: fence coverage
is a property of a local checkout, not of the corpus.

Nothing in this engine writes into a git directory any more, so a root that is
merely looked at comes away byte-identical, including the roots that refuse.

## Tests

`just test` runs `tools/test.sh --workspace --locked`; CI uses the same wrapper.
The wrapper clears `CCC_MRD_BIN`, `MERIDIAN_MRD_BIN`, `MERIDIAN_DAEMON_BIN`
and `MRD_BIN` in the test subprocess and reports which names were present.
The calling shell is unchanged. Identity assertions inside the tests remain
active; a direct Cargo invocation with an inherited override still refuses.
Export `CARGO_PROFILE_TEST_DEBUG=0` first — a full-debug `target/` in this
workspace costs ~26G and the flag is the repo's own CI lever. The `testsuite`
crate carries two frozen packs: the ground-truth pack (rung-1 parse truth:
every node reproduced byte-for-byte) and the read/put parity pack
(`data/parity/`, captured from the live host face). Three tests replay them:
`u0_read_parity` (addressing facts), `u4a1_render_parity` (rendered text) and
`u4a2_composed_read` (the composed op through the live serve loop, refusal
texts included). The CLI foundation's end-to-end gates live in
`crates/mrd/tests/e2e.rs`.

### Harness caveat (standing C)

Green tests on **tiny synthetic workspaces** do not prove every surface on a
**real corpus**. In particular:

- the operator SQL face (`mrd sql`, a DuckDB projection) cold-builds the
 whole corpus when no drawer cache serves it — slow on production trees, by
 design (§10.4);
- address and write paths must be verified against segment form and armed
 receipts, not against display-joined strings that only appear in harness
 fixtures.

Do not claim “proven end-to-end” without that caveat.

## Performance

Timing budgets run separately from correctness tests, behind `perf-walltime`.
The `rules_drift_cpu` integration target contains one test, so its cumulative
child-CPU counter cannot include children from neighbouring test cases. It
keeps the 1,500 ms budget and records wall time without gating it. The normal
suite retains `policy::armed::tests::drift_reads_each_distinct_pinned_page_once`,
which checks the read count deterministically.

`.github/workflows/perf.yml` runs on the standard GitHub-hosted
`ubuntu-24.04` runner on main pushes, pull requests and manual dispatches.
It pins Rust 1.99.1, limits measured commands to CPUs 0 and 1, and runs the
budgets serially after compilation. The runner class supplies 4 vCPUs and
16 GB RAM; its CPU model and image revision are recorded with every result.
GitHub does not promise identical physical hardware or an immutable OS image
between jobs. Criterion baseline and candidate revisions are therefore
measured on the same VM, with the same toolchain, affinity and corpus recipes.
Each revision has its own Cargo target directory, and the comparison consumes
exported measurements. Sharing compiled output between worktrees can reuse
the baseline executable for a candidate whose source timestamps are older.
Cross-run absolute timings are observations, not a claim of identical hardware.

The workflow discovers every `perf-walltime` test target from the manifests,
compiles them first, then executes each target separately. Existing budgets
remain unchanged. Woodpecker compiles these targets but does not execute their
timing budgets; its shared build host is the correctness lane.
Performance fixtures use the same temporary-cache drain setting as the CLI
correctness fixtures. Ephemeral SQL is measured inside a declared workspace
with daemon startup and cache roots disabled; a bare, undeclared directory
is a refusal case, not a performance fixture.
An isolated local diagnostic can be run with
`tools/test.sh --locked -p mrd --features perf-walltime --test rules_drift_cpu -- --nocapture`;
it is not a CI performance baseline.

`perfsuite` carries a claims registry (`crates/perfsuite/claims.toml`) whose
verdicts are computed, not asserted, and written to
`crates/perfsuite/results/` (`latest.json`, `RESULTS.md`). Tally over 23
claims: **2 PASS, 7 MEASURED, 14 UNTESTED** — PASS covers cold ingest and codec
bulk cost, the untested are perf rungs awaiting their first baseline. Refresh:

```sh
cargo bench -p perfsuite
```

`tools/ab-bench` compares release binaries of different commits from outside
the engine: it runs the same `mrd` commands against each binary, each with its
own cache root, daemon and copy of the fixture, in interleaved rounds, and
reports per-round medians with a gain, loss or none verdict. Nothing is
compiled into the trees under comparison, so any commit that builds can be an
arm. Scenarios, fixtures and the verdict rule: `tools/ab-bench/README.md`.

### The timing mode — `MRD_TIMING`

`perfsuite` measures a tree you built; `MRD_TIMING` measures the binary you
already shipped. It turns on a **timing-only** log — one line per completed
phase and nothing else — on a release binary, with no profiler, no debug build
and no rebuild. stdout, `--json` bodies and exit codes are byte-identical with
it on and off; it writes to stderr or a file, never stdout.

The value names the sink, **trimmed and matched case-insensitively** (`OFF`,
`" off "`, `off` are one answer):

| `MRD_TIMING` | Sink |
|---|---|
| unset, empty or all whitespace, `0`, `off`, `false`, `no` | **off** — no clock is read and nothing is written |
| `1`, `on`, `true`, `yes` | stderr |
| any other value | that path (trimmed), opened append, created if absent |

- **Refused, loudly, degrading to stderr**: a sink whose extension is `.md` or
  `.base` (hash-domain members), and a path that will not open.
- A **relative** path resolves against the process's working directory at the
  first phase. The daemon, auto-spawned with the client's cwd
  (`crates/mrd/src/daemon.rs`), keeps the fd for its lifetime: give it an
  absolute path.
- Several processes may share one file; the lines interleave, so read them by
  `who=`, never in order.
- The value is read **once per process**, at the first phase; a later change
  does nothing, and each refusal is said once.

#### Two line shapes, and the space that tells them apart

A **measurement** opens `mrd-timing` + a SPACE: exactly four `key=value` fields
in fixed order, `\n`-terminated, written in one `write_all`, so concurrent
threads interleave whole lines, never halves:

```text
mrd-timing cmd=run who=p41273.t1 phase=snapshot.read us=402118
```

- `cmd=` — the verb this process was entered with (`mrd run` ⇒ `run`, the
  daemon ⇒ `daemon`); it names the process, never one request. A verb with
  whitespace or a control character is refused and the label stays `mrd`. A
  diagnostic's text is sanitised the same way.
- `who=` — the emitter inside that process: `p<pid>.t<n>`, both halves digits,
  `n` a per-process thread ordinal minted on that thread's first line. **It is
  not a request id** — a reused thread keeps its ordinal — and on the daemon it
  is not a connection either.
  § The daemon's own lane is the only place that answers what
  `t` will actually be on a busy server.
- `phase=` — a dot marks a part of the phase it prefixes (`snapshot.read`
  inside `snapshot`), but containment is wider: `dispatch` contains `snapshot`,
  `eval` and `apply`, and `total` everything. **Do not sum the lines.**
  Containment table: `run-plane.md` § Timing phases.
- `us=` — elapsed wall clock in microseconds, integer, the same noun as the
  wire frame's `meta.duration_us`. No other unit and no float.

A **diagnostic** about the mode opens `mrd-timing` + a COLON:

```text
mrd-timing: cannot open `/nope/t.log` (No such file or directory) — writing to stderr instead.
```

So `grep '^mrd-timing '` — with the space — is exactly the measurements.

#### A line means the phase COMPLETED

A span abandoned on an error path — the `?` on a missing page, an early refusal
— reports nothing. `mrd run missing.md` reports `workspace.resolve`, the
refusal, then `total`, and no `page.load` line. `total` is the one phase that
reports even on a refusal: it measures the process, and the process completed
either way.

**A failure that is itself worth counting says so in its NAME.**
Load-sensitive call sites stop the span under a distinct name:
`currency.floor.<cause>.refused`, `door.floor.<cause>.refused`,
`door.refused.<cause>` (`run-plane.md` § Timing phases). Refusal and success
names are never summed.

Lines print in **completion order**: contained phases first, `total` last.

**Off costs nothing.** A phase whose sink is off holds no `Instant`: no clock
read, no allocation, no formatting, no write — one atomic load of the resolved
sink through `#[inline]` entry points (the release profile has no LTO). The
claim is code shape plus stdout byte-identity in
`crates/mrd/tests/timing_mode.rs`; measured wall-clock numbers are `perf.yml`'s
lane, never the PR lane.

**Two lanes, and only one of them is the caller's.** `mrd run` runs in the
calling process: its phases land on the caller's sink. `mrd script` and wire
clients hand the work to the resident daemon, so those phases land on the
daemon's sink. Nothing rides back on the wire: Law 2 puts host-facing types in
`wire` and `wire-contract.md`, not in an instrument. A client sees only the
frame's `meta.duration_us`, the server-side total. So set `MRD_TIMING` **in
the daemon's environment**: an auto-spawn inherits the client's environment, a
resident daemon kept its own and emits nothing — restart it, or let the idle
horizon do it.

**When a call auto-spawns.** Only when nothing serves the socket: no socket
file, a refused connect, a connection closed unanswered, or an answer that is
not a pong. A liveness probe the daemon accepts and holds unanswered past its
2 s bound met a live, busy daemon — an exited one cannot hold the connection —
so the call proceeds to that daemon and waits under the wedge cap, rather
than spawning a second daemon that could only lose the singleton flock.

**Where an auto-spawned daemon lives.** `setsid` detaches the daemon from the
client's session, not from its cgroup: on Linux a daemon a client spawns lives
in the client's systemd unit, and a unit stop with `KillMode=control-group`
ends it with the unit. So on Linux, for the live drawer — the cache root is
`.cache/meridian` under the home in the account's passwd entry, whatever `HOME`
says — the client, once its daemon answers, moves it into a transient user scope of its
own, `mrd-engine-<socket-stem>-<pid>.scope` in `app.slice`: one
`busctl StartTransientUnit` on the account's bus `/run/user/<uid>/bus` with a
2 s bound, `CollectMode=inactive-or-failed`, and the `memory.min` and
`memory.low` that `app.slice` carries as the scope's `MemoryMin` and
`MemoryLow`. Only a daemon this call spawned and that won the flock (the
pidfile names it) is moved; a flock loser has exited. No account bus: nothing
is attempted. A call that fails leaves the daemon serving where it is and
says so in one line, on stderr and in the daemon's `<cache-root>/registry/daemon.log`; it
never fails the spawn. Any other cache root (a
test sandbox, a fixture, a script that moves `HOME`) keeps its daemon in the caller's cgroup, so the
caller's teardown still reaps it. Not Linux: unchanged.

**A reader that closes stdout early.** `mrd sql … | head` ends quietly with exit
141, the status a shell gives a program ended by `SIGPIPE`, on every verb. A verb
that writes prints after its write, so the write stands.

#### The daemon's own lane — `<cache-root>/registry/daemon.log`

**The auto-spawn gives the daemon a voice**, which a detached daemon otherwise
lacks: its stderr is `<cache-root>/registry/daemon.log`, opened append inside
the persistent registry directory beside `state.json` and the `socket` pointer
(`${XDG_CACHE_HOME:-$HOME/.cache}/meridian/registry/daemon.log`). Placing it
under the cache root rather than beside the socket under `$XDG_RUNTIME_DIR/mrd/`
(which is a tmpfs on Linux) ensures the log survives a reboot and gives every
client and daemon sharing a cache root the same path regardless of
`XDG_RUNTIME_DIR`. When an older supervisor launches `mrd daemon` with stderr
attached to the legacy runtime-directory `<socket-stem>.log`, the daemon
mirrors `timing::say!` lines to `<cache-root>/registry/daemon.log` as well so
operational lines survive a reboot while the supervisor's own runtime log tail
continues to work. It carries the daemon's startup and
shutdown lines, any refusal or panic it dies with, the registry's operational
diagnostics and, while the mode is on, every `mrd-timing:` diagnostic, every
measurement that degraded to stderr, and the `MRD_TIMING=1` form.

- **The lane is unconditional; the MEASUREMENTS are the gate.** Null stdio
  would leave a detached daemon deaf to the refusals above and to
  `MRD_TIMING=1`, and mute about everything else. If the lane were gated, a
  daemon that died at startup — panic, unresolvable layout, unbindable socket,
  poisoned state file — would present only as "5 seconds slower". The client
  polls 5 s, degrades to the ephemeral engine, never refuses.
- **What a run that did not ask for the mode pays**: one file in the registry
  directory, a few lines per daemon lifetime, not per operation.
- **The degrade quotes it.** When a daemon this run spawned never binds, the
  client reads back the region that child appended and names the cause on its
  own stderr, with the lane's path.
- A voice that will not open is said on the **spawning client's** stderr; the
  daemon starts mute and says so.
- **A line the lane refuses is dropped; the daemon keeps serving.** On a full
  disk or a closed pipe every write fails, and the daemon's diagnostics go
  through `timing::say!`, which drops the line where `eprintln!` would panic
  the thread that wrote it (the accept, reaper, saver or a connection thread).
  Reads, `sql` and writes keep answering; only the lane goes quiet.
- Nothing rotates the file. It is yours to read and to remove.
- `mrd daemon` in the foreground keeps the terminal's stderr. A daemon another
  supervisor started with null stderr is still deaf; this covers the
  auto-spawn.

##### What `t` names here, and what it does not

Read a daemon sink as **folds, not requests**. Every phase the daemon emits
*while serving* comes from the corpus fold in `Registry::warm_or_build`. The
cold gate kicks that fold onto a background `drawer-rebuild` thread,
single-flight per workspace (`crates/registry/src/registry.rs` § `cold_gate`),
never the request thread. The only non-fold line is `phase=total`, on the main
thread at exit (a daemon that handed over ends without it) — so `t` is *which fold*:

| What you run | What the sink shows |
|---|---|
| Concurrent ops on DIFFERENT cold workspaces | one `who=` per workspace — they separate |
| Concurrent ops on the SAME cold workspace | **one** `who=`. One fold: the op that KICKED it waits (bounded), a later op is refused `corpus_warming` in milliseconds. Two ops, one emitter, nothing lost |
| Any op on a WARM workspace | **no daemon line at all** — nothing was folded, so nothing is measured |
| The prewarm sweep | its own `who=`, no connection behind it |

A missing `t2` is not a request that never ran: it is work already done, or done
once for two askers. For one request's server-side total, use
`meta.duration_us` (§ Two line shapes).

Which phases `mrd run` emits: `run-plane.md` § Timing phases. The instrument is
`crates/timing` (`laws.md` § Crate charters).

Which phases `mrd links` emits (same instrument and grammar): `snapshot.*`
and `corpus.build` come from `fs`, so they fire on the ephemeral path, on a
daemon without a residency host **and** for every other caller of those
functions; the cold build of a daemon with a host, the default, emits only `corpus.build` (`run-plane.md` § Timing phases —
read `cmd=` first). A warm daemon-served `links` emits neither on the
**client** sink: that fold happened in the daemon, on its own sink
(§ Two lanes). A phase that did not run emits no line.

| Phase | Inside | Emitted in | Covers |
|---|---|---|---|
| `total` | — | `mrd::run` | the whole process |
| `daemon.dial` | `total` | `mrd::engine::answer_links` | hello+links on the resident daemon, or the degrade decision; includes the `ensure_daemon` auto-spawn poll up to `SPAWN_READY_TIMEOUT` (5 s) |
| `snapshot` / `snapshot.*` | `total` OR `links.read` | `fs::domain_snapshot_with_leaves` | hash-domain walk + digest + fold. Once per mounted root on the in-process lanes (`mount_corpus::build_in_process`); a daemon without a residency host folds a mounted root once, when its resident engine is first warmed; under a host that cold build emits no `snapshot`, and a watch primed with no resident generation still does |
| `corpus.build` | `total` OR `links.read` | `fs::build_corpus`; under a residency host `registry::resident_update` with no resident prior | UTF-8 + `syntax::parse` of every member (under a host, the cold generation: every member the merkle §6.9 snapshot does not carry; restoring that snapshot is outside the phase). Once per mounted root on the in-process lanes: the workspace build in `total`, each mount build in `links.read`. Also `sql` / `check` / `walk` / `repair` / `retire` / daemon under their own `cmd=` — a daemon-served `walk`, `sql` or `links` parses a mounted root once, on the engine's cold warm, never per call |
| `check.excluded` | `total` | `mrd::check_cmd` | reading and parsing the out-of-domain pin holders the snapshot walk listed |
| `check.resolve` | `total` | `mrd::check_cmd` | a path-scoped check looking up, over one root's page names and frontmatter aliases, the pages a pin's inexact target can name |
| `check.resolve.daemon_sql` | `check.resolve` | `mrd::pins_lane` | one question of that lookup put to the running daemon, its 5 s wait included; without an answer `check.resolve.walk` follows |
| `check.resolve.walk` | `check.resolve` | `mrd::check_cmd` | the hash-domain walk that lists those names where no daemon that holds the root answered |
| `check.pins` | `total` | `mrd::check_cmd::assess` | colouring every pin in the interval |
| `check.core` | `total` | `mrd::check_cmd::assess` | the layer-0 core over the coloured pins, the anchoring questions to git included |
| `links.read` | `total` | `mrd::engine::in_process_links` | everything from the mount narrow to the v3 re-key |
| `json.render` | `total` | `mrd::engine::run_command` | `serde_json::to_string_pretty` of the envelope |
| `json.write` | `total` | same | `println!("{text}")` — stdout is a `LineWriter`, so the trailing newline flushes the envelope inside this span |

## Known gaps

- Perf rungs are largely UNTESTED pending baselines (tally above).
- `policy` verdicts ride every splice response as `[]` until rule packs load;
 packs are the host's concern.
- **`require_fingerprint` has no CLI spelling.** `links.require_fingerprint`
 is a served wire cap (`wire-contract.md` §10.2; release §2.1), but
 `mrd links --require-fingerprint` answers `unknown flag`, exit 2. The §10.2
 posture — refuse with `stale_view`, never answer in an unnamed tense — is
 socket-only.
- **CLI-committed writes advance the fingerprint, never `changes_seq`.** An
 `mrd put` commit moves the fingerprint the daemon serves immediately and mints
 no Delta, so `changes_seq` is unchanged (`wire-contract.md` §18 row 12).
 Polling it as a change monotone misses every CLI-lane write — diff by
 fingerprint (§4.7).
- **A lock row has no retire verb.** `mrd pin` mints a row; `mrd rm` removes
 a page; nothing removes ONE row from a page's meridian-lock. A row the engine
 cannot read, or one that attests nothing — a `^anchor` minted under a heading
 serves the heading line alone (3–9 words; measured on home-wiki at
 `ff883de40`: six such rows on five pages, fingerprints equal to the heading
 spans) — can only leave by hand. The ask: `mrd unpin <PAGE> <TARGET>#<SELECTOR>` (or
 `mrd pin --retire`) — remove exactly one row, matched on object + path +
 fingerprint, refuse when absent or ambiguous (exit 1, nothing written),
 leave the target's anchor in place (another row may address it), print the
 removed row plus the page's pin counts before and after in `pin`'s receipt
 shape (`--json` too), and let the `## Inputs` twin line be the caller's —
 a twin drop is prose, not lock bytes. A `--dry` that shows the row is the
 read half.
- **The human sections read serves no pin proof.** `mrd read PAGE --section
 SEL` prints `fp:` (the file's `b3a:` token) and the section `rev`; neither is
 the `fp1.` fingerprint `mrd pin --fingerprint` checks, and only `--json`
 serves that (`.read.sections[0].fingerprint`). The `pin_proof_required`
 refusal says to pin again "with the `fingerprint` that read serves" and never
 names `--json`, so a caller who copies a token from the human face is refused
 with no way to the right one. The fix is either half: print the `fp1.` token
 beside the section `rev` on the human face, or have the refusal name `--json`
 and the field.
- **Full-corpus passes still hold the memo lock.** The cookie-timeout,
 rename-in and overflow floors sweep the corpus under the workspace's memo
 lock. `fs::update_corpus` is shared by the readers that miss at one fold:
 they wait for the pass running at that fold and serve its generation
 (`node-rev-merkle-spec.md` §6.8). A reader runs a pass of its own when none
 is running at its fold, and when the pass it waited for published nothing
 at that fold; readers at different folds each run their own. The pass's
 share of a read thread under that sharing is unmeasured: run once per
 waiting reader, it took 487 of 2,158 profile samples on one read thread, on
 a 63k-document sessions root under ~60 agents. Done when no full-corpus
 pass holds the lock that readers wait on.
- **An abandoned request keeps costing work.** A caller that disconnects or
 passes its deadline does not cancel the op: the same load logged 489
 broken-pipe replies, with reads finishing 100–1,392 s after a 10 s caller had
 left. `sql_op`'s `lock_timeout` bounds only the wait, never the holder's
 query. Done when a disconnect or an expired deadline cancels the op.
- **A spawn burst's first prompts are slow.** Steady-state prompts on that root
 run at p50 0.07 s, but each first prompt of a 10-seat spawn burst took
 11–27 s, with a 49 s `run` seen after a budget eviction; card birth can take
 25 s, leaving the hook pass about 32 s against the harness's 30 s cap. Done
 when a new seat's first prompt stays under 2 s, measured under a burst of 10
 or more seats, with no broken pipe on card birth.
- **A per-run checkout pays a cold projection every run.** A batch caller that
 adds a fresh detached git worktree of the wiki for each run and runs `mrd
 check` inside it (meeting-ingest's gate pass does) opens a new workspace each
 time, so every run builds the corpus projection from nothing and none of it is
 reused by the next. Done when a run reuses one workspace, or reads the main
 root.

Accepted residuals (attestation surfaces) — documented, not prevented. Full statements in
`wire-contract.md` § Named residuals.

- **G1** a `--vibe` blob is reachable from no ref, so its durability horizon is
 `gc.pruneExpire` (git default two weeks). The vibe-debt gauge measures that
 window; only committing the file anchors it.
- **G2** the write flock serializes COOPERATING writers only; an out-of-band
 write is detected by the drift color, never prevented. The git pre-commit
 fence is stage-3.
- **G3** a pin writes two inodes, not all-or-nothing; a failure between them
 leaves a rev-neutral, slug-derived anchor that a re-pin reuses and heals —
 never silent corruption.
- **G4** refs are intra-root only. Cross-root addressing, the mount table and
 the MERIDIAN.md config engine are stage-3; stage 2 keeps the seam open without
 entrenching "there is exactly one root".
- **G5** anchor promotion into an unowned target churns that file's CAS token;
 accepted for the core loop because it is rev-neutral. The fence and authz
 tightening are stage-3.

Also stage-3, and NOT shipped: full-document re-attest — no read-mint ledger to
unify with the persisted `^receipt` projection. Pin proof rides the request
(wire-contract § A.3); the engine records no reads.
