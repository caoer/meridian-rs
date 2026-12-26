//! § A.7 `script` — the in-process lane of the run plane's script entry
//! (phase-2 script-plane ruling, 2026-08-12; `docs/wire-contract.md` § A.7,
//! `docs/run-plane.md` § The script entry, the entry-world amendment).
//!
//! One frame carries the whole program. The daemon runs the currency pass
//! ONCE at entry, pins the entry world (an [`std::sync::Arc`] clone of the resident
//! engine — a rebuild swaps the map entry while the held clone keeps the
//! entry generation alive for exactly this attempt), evaluates the program
//! in-process under the kernel's own containment, threads each armed row's
//! CAS token from the ENTRY world, and commits through the one write
//! choke-point under the §4.6 TOUCH-SET premises (run-plane amendment,
//! 2026-08-15): entry-vs-live at exactly the nodes the attempt touched,
//! never the whole-corpus entry fingerprint. The trace is the response body.
//!
//! Laws held here, each pinned by a test in this module or in
//! `tests/script_op.rs`:
//!
//! - **Entry world**: reads of hash-domain members serve the pinned entry
//!   state — foreign mid-program changes to the domain are invisible; the
//!   commit verifies entry-vs-live at the TOUCH SET (§4.6), so a moved
//!   touched node refuses and nothing lands, while foreign motion outside
//!   the touch set never refuses. An out-of-domain path stays addressable
//!   (§12.1: hash domain ⊂ addressable domain) and serves from a live
//!   single-file disk load, outside the pin exactly as the fingerprint never
//!   covered its bytes — the wire lane serves what the CLI lane serves.
//! - **Read-your-own-writes**: a read of a target the program itself armed
//!   serves the ARMED content and that content's own rev.
//! - **Entry-rev threading**: license-free since the CAS relaxation (ruling
//!   2026-08-13) — every rev-less row values from the entry world; an overlay
//!   rev is never a CAS token. Consistency lives at the commit's §5.1 world
//!   guard, not in a read ritual.
//! - **Containment**: the kernel's fuel/mem/depth/source ceilings and
//!   `catch_unwind` (both inside `effects::eval_script`); the wall clock
//!   binds at entry, at every read builtin, and pre-commit.
//! - **Not the banned snapshot**: the pin is attempt-scoped; nothing survives
//!   the answer (the engines map still holds ONE generation).

use std::path::Path;
use std::time::Instant;

use effects::trace::{CommitLeg, Refusal, ScriptTrace};
use effects::{
    ArmedEdit, ReadFault, ScriptCtx, ScriptHost, ScriptLimits, SecFacts, TocEntry, TocFacts,
};
use model::catalog::{DocumentCatalog, MemberFault};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use wire::{ErrorBody, ErrorCode, PlanEdit, ReadSel, Recovery, ResponseBody};

use crate::engine::WorkspaceEngine;
use crate::registry::Registry;
use wire_serve::rev::Rev;

/// The entry generation as this lane reads it (merkle-spec §6.8): membership,
/// the unserved conditions and the leaf set from metadata, a body only under
/// a lease. Attempt-scoped — it borrows the engine the attempt pinned.
#[derive(Clone, Copy)]
struct Entry<'w> {
    catalog: &'w (dyn DocumentCatalog + Sync),
    unserved: &'w std::collections::BTreeMap<String, String>,
    leaves: &'w model::Leaves,
}

impl<'w> Entry<'w> {
    fn of(world: &'w WorkspaceEngine) -> Self {
        Self {
            catalog: world,
            unserved: &world.unserved,
            leaves: &world.leaves,
        }
    }

    /// The leaf digest the entry fingerprint folds for `path`, `None` when
    /// the entry hash domain holds no such member. A member's leaf is its
    /// descriptor's; only a generation that recorded none reads the body.
    fn leaf(&self, path: &str) -> Result<Option<[u8; 32]>, MemberFault> {
        if self.catalog.revision(path).is_none() {
            return Ok(self
                .unserved
                .get(path)
                .map(|condition| model::leaf_digest(condition.as_bytes())));
        }
        if let Some(leaf) = self.leaves.get(Path::new(path)) {
            return Ok(Some(*leaf));
        }
        model::catalog::scan(self.catalog, path, |doc| {
            model::leaf_digest(doc.raw.as_bytes())
        })
    }
}

/// A member the entry generation knows and cannot lease, as a read fault's
/// reason: the §8 code leads, as the unserved arm's does.
fn member_reason(fault: &MemberFault) -> String {
    if fault.is_transient() {
        format!("workspace_busy: {fault} — transient; retry")
    } else {
        format!("io_error: {fault}")
    }
}

/// The same fault met while valuing the commit: nothing was issued.
fn member_refusal(fault: &MemberFault) -> CommitLeg {
    let recovery = if fault.is_transient() {
        Recovery::Retry
    } else {
        Recovery::Env
    };
    CommitLeg::Refused(Refusal::minted(
        recovery,
        format!(
            "{} — the entry world could not serve a member the commit is valued from, so NO \
             splice was issued: nothing was sent, nothing landed, no fingerprint advanced",
            member_reason(fault)
        ),
    ))
}

/// Serve one `script` frame end to end, answering the full NDJSON line.
///
/// Routed from `handle_line` BEFORE the generic `serve_wire` path because the
/// success body is the run-plane `ScriptTrace`, not a [`ResponseBody`]
/// variant — the trace embeds the §4.4 splice response verbatim, and one
/// commit-fact shape means the wire types stay untouched. Error frames stay
/// typed and leave through the ordinary v2/v3 renderer.
pub(crate) fn serve_line_with_peer(
    registry: &Registry,
    attached: Option<&Path>,
    obj: &Map<String, Value>,
    rev: Rev,
    peer_pid: Option<u32>,
) -> String {
    let id = obj.get("id").and_then(Value::as_u64);
    // The slow-op ledger (`docs/run-plane.md` § The slow-op line), opened
    // with the clock the duration is measured from.
    let ledger = timing::op::begin();
    let started = Instant::now();
    // Strict decode first (rev-agnostic), then the v3 gate — the read/create
    // dispatch order, so a malformed frame teaches its field wall on any rev.
    let op = match wire_serve::decode::decode(obj, rev) {
        Ok(op) => op,
        Err(error) => return error_line(id, *error, rev),
    };
    if rev != Rev::V3 {
        return error_line(id, ErrorBody::new(ErrorCode::UnknownOp), rev);
    }
    let Some(ws) = attached else {
        return error_line(
            id,
            *wire_serve::bad_request("no workspace bound — send `hello` with a `workspace` first"),
            rev,
        );
    };
    let wire::Op::Script {
        source,
        args,
        files,
        actor,
        now,
        receipt,
        if_root,
        dry,
        expect_armed,
        effects,
        invocation,
        token_count_endpoint,
        scope,
        guards,
    } = op
    else {
        // decode() maps the "script" tag to Op::Script only; any other arm
        // here is a routing defect, answered loud rather than misdispatched.
        return error_line(id, ErrorBody::new(ErrorCode::Internal), rev);
    };
    let request = ScriptArgs {
        id,
        source,
        args,
        files,
        actor,
        now,
        receipt,
        if_root,
        dry: dry.unwrap_or(false),
        expect_armed,
        effects,
        invocation,
        token_count_endpoint,
        scope,
        guards,
        peer_pid,
    };
    fs::WriteLock::clear_last_busy_holder();
    let result = serve(registry, ws, &request);
    let elapsed = started.elapsed();
    let actor_ref = request.actor.as_deref().filter(|s| !s.is_empty());
    crate::server::log_slow_op_with_meta(
        "script",
        elapsed,
        Some(ws),
        &ledger,
        crate::server::SlowOpMeta {
            peer_pid,
            query_hash: None,
            actor: actor_ref,
        },
    );
    match result {
        Ok(trace) => {
            let body = serde_json::to_value(&trace).expect("a ScriptTrace serializes");
            let mut frame = json!({"id": id, "ok": true, "body": body});
            let duration_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
            wire_serve::rev::attach_meta(&mut frame, duration_us);
            let mut line = serde_json::to_string(&frame).expect("a script frame serializes");
            line.push('\n');
            line
        }
        Err(error) => {
            let path = script_path_summary(&request.files);
            crate::server::log_refused_write(
                "script",
                &path,
                &error,
                rev,
                elapsed,
                Some(ws),
                crate::server::RefusedWriteMeta {
                    peer_pid,
                    actor: actor_ref,
                },
            );
            error_line(id, *error, rev)
        }
    }
}

fn script_path_summary(files: &[String]) -> String {
    match files {
        [] => "<script>".to_owned(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first}(+{})", rest.len()),
    }
}

/// One typed error frame, rendered per negotiated rev (the `wire_line` path).
fn error_line(id: Option<u64>, error: ErrorBody, rev: Rev) -> String {
    crate::server::wire_line(
        &wire::Response {
            id,
            ok: false,
            payload: wire::ResponsePayload::Error { error },
        },
        rev,
        None,
    )
}

/// The decoded request, owned.
struct ScriptArgs {
    id: Option<u64>,
    source: String,
    args: std::collections::BTreeMap<String, String>,
    files: Vec<String>,
    actor: Option<String>,
    now: Option<String>,
    receipt: Option<wire::ReceiptAddr>,
    if_root: Option<wire::Root>,
    dry: bool,
    expect_armed: Option<String>,
    /// Effects mode (script-effects ruling): non-empty switches to the LIVE
    /// program model. The decode wall owns the combination laws.
    effects: Vec<String>,
    /// The host-minted run-identity base, present exactly with `effects`.
    invocation: Option<String>,
    /// The harness measuring endpoint for the `token_count` effect (leg B):
    /// present exactly when the effect is declared AND the consumer bound
    /// one. The decode wall refuses it without the effect; absent with the
    /// effect declared is legal — the builtin then refuses "unbound".
    token_count_endpoint: Option<String>,
    /// §5.4 sugar — widening only; the commit's authority is the touch set.
    scope: Option<wire::Path>,
    /// §5.4 list — widening only.
    guards: Vec<wire::GuardEntry>,
    /// Unix socket peer credentials for refused-write attribution.
    peer_pid: Option<u32>,
}

/// The § A.7 literals-first refusal for an illegal `files[]` list, or `None`
/// when the members are legal.
///
/// A pattern expands IN PLACE, so every member standing after it binds at an
/// index that moves with the day's match count: measured, a zero-match pattern
/// rebound the literal the caller addressed as `files[1]` to `files[0]` and
/// armed mode applied the retargeted write. Dry and armed refuse alike — arm
/// and commit are two calls, and a dry-only warning cannot hold the door the
/// armed call walks through.
fn member_order_refusal(files: &[String]) -> Option<Refusal> {
    let (pattern, literal) = policy::first_member_order_fault(files)?;
    let literals = files.iter().filter(|m| !policy::is_glob_pattern(m)).count();
    Some(Refusal::minted(
        Recovery::Fix,
        format!(
            "files_member_order: files[{pattern}] is the pattern \"{}\" and files[{literal}] is \
             the literal path \"{}\" standing after it. A pattern expands in place, so that \
             literal binds at whatever index the day's match count leaves it — on a zero-match \
             day it becomes files[{pattern}], and a fixed-index write lands on a document you \
             did not name. Nothing was evaluated, nothing was armed, and the workspace is \
             unchanged. re-issue with every literal member BEFORE every pattern member — the \
             literals then bind at files[0..{literals}] in call order, whatever the patterns \
             match",
            files[pattern], files[literal],
        ),
    ))
}

/// The pre-eval caller guard, § A.7's malformed arm first (§5.7 family;
/// dogfood break #7, script door): a pin that is not a `Root`-family token
/// refuses as INPUT (`fix`), never as a moved world — comparing it would
/// render an expected/live pair that can look character-identical (one
/// leading space) under a `conflict` whose re-read remedy loops.
/// `model::parse_root` is the grammar authority; version families untouched —
/// a grammatical retired/future token is never malformed. The entry pin never
/// admits the reserved `absent` (§5.6 premise vocabulary): a script evaluates
/// against the world that exists. A well-formed pin that differs from the
/// entry keeps its `conflict` meaning; `None` = the guard holds.
fn entry_pin_refusal(pinned: &wire::Root, entry: &str) -> Option<ScriptTrace> {
    if model::parse_root(&pinned.0).is_none() {
        return Some(ScriptTrace::entry_refused(
            entry,
            Refusal::minted(Recovery::Fix, wire::malformed_entry_pin_teaching(&pinned.0)),
        ));
    }
    (pinned.0 != entry).then(|| ScriptTrace::guard_refused(entry, pinned.0.clone()))
}

/// The attempt: entry pass → pin → eval → thread → gate → commit → trace.
///
/// # Errors
/// A §8 frame ONLY for what never reached the entry: a cold workspace whose
/// drawer is rebuilding in the background (`corpus_warming`, retry — §3.2),
/// the entry pass itself failing (env class), or the reaper winning the
/// warm→pin race (retry). Once an entry fingerprint exists, every exit is a
/// trace.
fn serve(
    registry: &Registry,
    ws: &Path,
    request: &ScriptArgs,
) -> Result<ScriptTrace, Box<ErrorBody>> {
    // §3.2 cold gate first: a cold workspace's entry pass would be the
    // whole-corpus build — it rebuilds in the background and the entry
    // never begins (`corpus_warming`, retry).
    crate::server::cold_gate_wire(registry, ws)?;
    // ONE currency pass, at entry (Law A-3c scope unchanged, moved in time).
    registry.warm_or_build(ws).map_err(|e| {
        let mut error = ErrorBody::new(ErrorCode::IoError);
        error.message = Some(format!("the entry pass could not prove the corpus: {e}"));
        Box::new(error)
    })?;
    // Pin the entry world. A reaper that won the warm→pin race is the same
    // transient the read path names (`corpus_race`, retry).
    let Some(world) = registry.engine_snapshot(ws) else {
        let mut error = ErrorBody::new(ErrorCode::CorpusRace);
        error.message = Some(
            "the warm engine was reaped between the entry pass and the pin — transient; retry"
                .to_owned(),
        );
        return Err(Box::new(error));
    };
    Ok(serve_in(registry, ws, request, &world))
}

/// One attempt over the entry world it pinned (run-plane § the entry-rev
/// law): every read, every threaded rev and every commit premise is
/// `world`'s. Nothing here selects another generation, so a write landing
/// after the pin meets the door as a moved premise.
fn serve_in(
    registry: &Registry,
    ws: &Path,
    request: &ScriptArgs,
    world: &WorkspaceEngine,
) -> ScriptTrace {
    let entry = world.at_fingerprint.0.clone();

    // The caller's own pre-eval guard: zero evaluation, zero reads.
    if let Some(pinned) = &request.if_root
        && let Some(refused) = entry_pin_refusal(pinned, &entry)
    {
        return refused;
    }

    // § A.7 literals-first, checked before expansion so the illegal list is
    // never bound.
    if let Some(refusal) = member_order_refusal(&request.files) {
        return ScriptTrace::entry_refused(entry, refusal);
    }

    // § A.7 pattern expansion, at entry, against the entry world's hash-domain
    // membership — the same walk that pinned the entry fingerprint, so the
    // expansion is deterministic within the attempt. Matching is the ONE scope
    // glob grammar (`policy::expand_globs`); the rows ride the recording so
    // the trace shows them and replay replays them. Zero matches contributes
    // zero paths — data, not a refusal.
    let (files, expansions) = if request.files.iter().any(|m| policy::is_glob_pattern(m)) {
        let corpus: Vec<String> = world
            .revisions()
            .map(|(path, _)| path.to_owned())
            .chain(world.unserved.keys().cloned())
            .collect();
        let (expanded, rows) = policy::expand_globs(&request.files, &corpus);
        let records = rows
            .into_iter()
            .map(|(pattern, matched)| effects::ExpansionRecord { pattern, matched })
            .collect();
        (expanded, records)
    } else {
        (request.files.clone(), Vec::new())
    };

    // Effects mode: the LIVE program model (script-effects ruling, § A.7
    // effects paragraph). Forked here — after the entry fingerprint is known
    // (it rides the trace as the world-at-start fact) and before the pure
    // lane's pinned-world machinery, none of which this model uses.
    if !request.effects.is_empty() {
        return live_serve(registry, ws, request, &entry, files, expansions);
    }

    let deadline = Instant::now() + effects::DEFAULT_WALL_CLOCK;
    let ctx = ScriptCtx {
        id: "script".to_owned(),
        args: request.args.clone(),
        files,
        effects: Vec::new(),
    };
    let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
    let (mut eval, unhashed_reads) = {
        let mut host = EntryWorldHost {
            entry: Entry::of(world),
            root: wire::Root(entry.clone()),
            ws: fs::WorkspaceRoot(ws.to_path_buf()),
            deadline,
            actor: request.actor.clone().unwrap_or_default(),
            overlay: None,
            unhashed_reads: std::cell::RefCell::new(std::collections::BTreeMap::new()),
        };
        let eval = effects::eval_script(&request.source, &ctx, ScriptLimits::default(), &mut host);
        (eval, host.unhashed_reads.into_inner())
    };
    // The expansion rows are entry facts: every exit below carries them.
    eval.recording.expansions = expansions;

    // A failed evaluation never commits; zero armed is the read-class exit.
    if eval.outcome.is_err() || eval.armed.is_empty() {
        return ScriptTrace::assemble(entry, &eval, CommitLeg::NotIssued);
    }

    // Entry-rev threading, license-free: the value is the entry world's
    // (run-plane § the entry-rev law, as amended by the CAS relaxation).
    let root = wire::Root(entry.clone());
    match thread_entry_with_unhashed(
        &eval.armed,
        Entry::of(world),
        &ws_root,
        &root,
        &unhashed_reads,
    ) {
        Ok(armed) => eval.armed = armed,
        Err(fault) => return ScriptTrace::assemble(entry, &eval, member_refusal(&fault)),
    }
    let leg = issue(
        registry,
        ws,
        request,
        &eval,
        Entry::of(world),
        &entry,
        deadline,
    );
    ScriptTrace::assemble(entry, &eval, leg)
}

/// The threaded armed set's way to the door: the caller's armed-set gate, the
/// pre-commit wall clock, then the one commit.
fn issue(
    registry: &Registry,
    ws: &Path,
    request: &ScriptArgs,
    eval: &effects::ScriptEval,
    world: Entry<'_>,
    entry: &str,
    deadline: Instant,
) -> CommitLeg {
    // The pre-splice armed-set gate — after threading, before anything is
    // issued; same wording as the CLI lane, one law two doors.
    if let Some(expected) = &request.expect_armed {
        let actual = effects::digest::armed_digest(&effects::digest::ArmedRow::of_all(&eval.armed));
        if *expected != actual {
            return CommitLeg::Refused(Refusal::minted(
                Recovery::Fix,
                format!(
                    "expect_armed_mismatch: this run armed {actual}, the caller pinned \
                     {expected}. The armed set is not the one that was authorized, so NO \
                     splice was issued — nothing was sent, nothing landed, no fingerprint \
                     advanced. re-arm: run the arm leg again and gate the set it publishes"
                ),
            ));
        }
    }

    // Wall site 3: pre-commit. Nothing issued on a lapsed clock.
    if Instant::now() > deadline {
        return CommitLeg::Refused(Refusal::minted(
            Recovery::Retry,
            "the script entry's wall clock elapsed before the commit was issued — the armed \
             edits were never sent, nothing landed, and no fingerprint advanced. re-run: the \
             reads that ran cost the budget",
        ));
    }
    commit(registry, ws, request, eval, world, entry)
}

/// Effects mode: the LIVE program (script-effects ruling, 2026-08-13;
/// `docs/run-plane.md` § Effects mode). `read()` serves the live disk NOW;
/// `put()` applies NOW through the wire splice door with the guard's own
/// `force` bypass — no rev, no snapshot, no CAS; `run()` executes at call
/// time through the § A.8 seam and its row is the program's value. No commit
/// leg, no armed set, no rollback; the trace records the acts in call order
/// and the outcome word is `effects`.
fn live_serve(
    registry: &Registry,
    ws: &Path,
    request: &ScriptArgs,
    entry: &str,
    files: Vec<String>,
    expansions: Vec<effects::ExpansionRecord>,
) -> ScriptTrace {
    let deadline = Instant::now() + effects::DEFAULT_WALL_CLOCK;
    let ctx = ScriptCtx {
        id: "script".to_owned(),
        args: request.args.clone(),
        files,
        effects: request.effects.clone(),
    };
    let (eval, acts) = {
        let mut host = LiveHost {
            registry,
            ws: fs::WorkspaceRoot(ws.to_path_buf()),
            ws_path: ws.to_path_buf(),
            root: wire::Root(entry.to_owned()),
            deadline: std::cell::Cell::new(deadline),
            actor: request.actor.clone().unwrap_or_default(),
            now: request.now.clone(),
            // Decode wall: effects ⇒ invocation present.
            invocation: request.invocation.clone().unwrap_or_default(),
            token_count_endpoint: request.token_count_endpoint.clone(),
            peer_pid: request.peer_pid,
            run_seq: std::cell::Cell::new(0),
            reads_seen: std::cell::Cell::new(0),
            acts: std::cell::RefCell::new(Vec::new()),
        };
        let mut eval =
            effects::eval_script(&request.source, &ctx, ScriptLimits::default(), &mut host);
        // Entry facts ride the live lane's trace too.
        eval.recording.expansions = expansions;
        let acts = host.acts.into_inner();
        (eval, acts)
    };
    // The base trace: reads in call order (the recording's), outcome by the
    // pure assembler — then this model's own words: interleave the live acts
    // at their recorded positions and rename a clean exit `effects`.
    let outcome_ok = eval.outcome.is_ok();
    let mut trace = ScriptTrace::assemble(entry.to_owned(), &eval, CommitLeg::NotIssued);
    for (inserted, (after_reads, act)) in acts.into_iter().enumerate() {
        let mut index = 0usize;
        let mut reads_passed = 0usize;
        for (i, e) in trace.trace.iter().enumerate() {
            index = i + 1;
            if matches!(
                e,
                effects::trace::TraceEntry::Read(_) | effects::trace::TraceEntry::Echo(_)
            ) {
                reads_passed += 1;
            }
            if reads_passed >= after_reads {
                break;
            }
        }
        if after_reads == 0 {
            // An act before the first read still happened after the entry
            // facts — never ahead of the expansion/bound rows that open the
            // trace (order-bind ruling: the binding is the header).
            index = trace
                .trace
                .iter()
                .take_while(|e| {
                    matches!(
                        e,
                        effects::trace::TraceEntry::Expanded(_)
                            | effects::trace::TraceEntry::Bound { .. }
                    )
                })
                .count();
        }
        let at = (index + inserted).min(trace.trace.len());
        trace.trace.insert(at, act);
    }
    if outcome_ok {
        trace.outcome = effects::trace::ScriptOutcome::Effects;
    }
    trace
}

/// The effects-mode host: live disk reads, immediate splices, call-time runs.
/// Every act is journaled with the read count at act time, so the trace can
/// interleave acts and reads in true call order.
struct LiveHost<'a> {
    registry: &'a Registry,
    ws: fs::WorkspaceRoot,
    ws_path: std::path::PathBuf,
    root: wire::Root,
    /// The script clock's deadline. A cell because a live `run()` pushes it
    /// forward by the run's own elapsed — the run plane's walks and child are
    /// metered on the run plane's own budget (`run.timeout_secs`), never the
    /// caller's script clock (dogfood r2 D-USER F8).
    deadline: std::cell::Cell<Instant>,
    actor: String,
    now: Option<String>,
    invocation: String,
    /// The harness measuring endpoint (leg B) — the consumer daemon's own
    /// socket, dialed per `token_count()` call. None refuses "unbound".
    token_count_endpoint: Option<String>,
    peer_pid: Option<u32>,
    run_seq: std::cell::Cell<u32>,
    reads_seen: std::cell::Cell<usize>,
    acts: std::cell::RefCell<Vec<(usize, effects::trace::TraceEntry)>>,
}

impl LiveHost<'_> {
    fn within_deadline(&self, what: &str) -> Result<(), effects::EffectFault> {
        if Instant::now() > self.deadline.get() {
            return Err(effects::EffectFault {
                reason: format!(
                    "the script entry's wall clock elapsed before {what} — budgets bind \
                     unchanged in effects mode"
                ),
            });
        }
        Ok(())
    }

    fn load_live(&self, path: &str) -> Result<model::Document, String> {
        wire_serve::load_doc(&self.ws, &wire::Path(path.to_owned())).map_err(|e| error_text(&e))
    }
}

impl ScriptHost for LiveHost<'_> {
    fn toc(&mut self, path: &str, _armed: &[ArmedEdit]) -> Result<TocFacts, ReadFault> {
        let fault = |reason: String| ReadFault {
            path: path.to_owned(),
            section: None,
            reason,
        };
        if Instant::now() > self.deadline.get() {
            return Err(fault("the script entry's wall clock elapsed".to_owned()));
        }
        let doc = self.load_live(path).map_err(fault)?;
        self.reads_seen.set(self.reads_seen.get() + 1);
        Ok(toc_facts_of(&doc, path, &self.root))
    }

    fn cat(
        &mut self,
        path: &str,
        section: &ReadSel,
        _armed: &[ArmedEdit],
    ) -> Result<SecFacts, ReadFault> {
        let fault = |reason: String| ReadFault {
            path: path.to_owned(),
            section: Some(section.display()),
            reason,
        };
        if Instant::now() > self.deadline.get() {
            return Err(fault("the script entry's wall clock elapsed".to_owned()));
        }
        let doc = self.load_live(path).map_err(fault)?;
        let sec = wire_serve::read::selector_to_secref(&doc, section).map_err(fault)?;
        let facts = match wire_serve::read::cat(&doc, Some(sec)) {
            Ok(ResponseBody::Cat {
                content, node_rev, ..
            }) => SecFacts {
                text: content,
                rev: node_rev.0,
            },
            Ok(_) => unreachable!("wire_serve::read::cat answers a Cat body"),
            Err(error) => return Err(fault(error_text(&error))),
        };
        self.reads_seen.set(self.reads_seen.get() + 1);
        Ok(facts)
    }

    fn actor(&self) -> &str {
        &self.actor
    }

    fn put_live(
        &mut self,
        path: &str,
        items: Vec<PlanEdit>,
        line: u32,
    ) -> Result<(), effects::EffectFault> {
        self.within_deadline("a live put")?;
        let refuse = |reason: String| effects::EffectFault { reason };
        let args = wire_serve::write::SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path(path.to_owned()),
            origin: wire_serve::guard::Origin::Wire,
            actor: (!self.actor.is_empty()).then(|| self.actor.clone()),
            now: self.now.clone(),
            receipt: None,
            // The ruled model: no rev, no snapshot, no CAS — the guard's own
            // `force` bypass, under the same write flock as every splice.
            if_root: None,
            dry: false,
            force: true,
            edits: Vec::new(),
            plan_edits: items.clone(),
            pin: None,
            fields: std::collections::BTreeMap::default(),
        };
        let put_started = Instant::now();
        let actor_ref = (!self.actor.is_empty()).then_some(self.actor.as_str());
        fs::WriteLock::clear_last_busy_holder();
        let (ring, cache) = self
            .registry
            .door_pair_within(&self.ws_path, None, true)
            .map_err(|e| {
                let code = if e.kind() == std::io::ErrorKind::WouldBlock {
                    ErrorCode::WorkspaceBusy
                } else {
                    ErrorCode::IoError
                };
                crate::server::log_refused_write(
                    "script",
                    path,
                    &ErrorBody::new(code),
                    Rev::V3,
                    put_started.elapsed(),
                    Some(&self.ws_path),
                    crate::server::RefusedWriteMeta {
                        peer_pid: self.peer_pid,
                        actor: actor_ref,
                    },
                );
                refuse(format!("put: {e}"))
            })?;
        let plane = crate::ring::DoorPlane::published(self.registry, &self.ws, &ring, &cache);
        let observe = || plane.observe();
        let sql_world = crate::mw_sql::ResidentSql::new(self.registry, &self.ws_path, &cache);
        let outcome = wire_serve::write::splice(
            &self.ws,
            Some(&plane),
            &args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: Some(&sql_world),
                feed: Some(&plane),
            }),
        )
        .map_err(|e| {
            crate::server::log_refused_write(
                "script",
                path,
                &e,
                Rev::V3,
                put_started.elapsed(),
                Some(&self.ws_path),
                crate::server::RefusedWriteMeta {
                    peer_pid: self.peer_pid,
                    actor: actor_ref,
                },
            );
            refuse(format!("put: {}", error_text(&e)))
        })?;
        // The sink recorded the frame inside the flock (`SeqSink::committed`);
        // the outcome's frame is data here, never re-advanced.
        let fingerprint_after = outcome
            .committed
            .as_ref()
            .map(|frame| frame.delta.root_after.0.clone());
        self.acts.borrow_mut().push((
            self.reads_seen.get(),
            effects::trace::TraceEntry::Wrote(effects::trace::WroteEntry {
                path: path.to_owned(),
                line,
                edits: items.len(),
                fingerprint_after,
            }),
        ));
        Ok(())
    }

    fn run_live(
        &mut self,
        page: &str,
        task: Option<&str>,
        args: Vec<String>,
        env: std::collections::BTreeMap<String, String>,
        dry: bool,
        line: u32,
    ) -> Result<Value, effects::EffectFault> {
        self.within_deadline("a live run")?;
        let seq = self.run_seq.get();
        self.run_seq.set(seq + 1);
        let invocation = format!("{}-r{seq}", self.invocation);
        // The in-script `run()` builtin drives the SHIPPED task path only —
        // it addresses a task by NAME and takes no mode. The load/fire modes
        // are a wire-target shape; a script that wants one composes the
        // `run` op, it does not gain a second spelling here.
        let target = wire::RunTarget::task_target(
            page.to_owned(),
            task.map(str::to_owned),
            args,
            env,
            Some(dry),
        );
        // Delta honesty (§ A.7 effects paragraph): a live run() mints per
        // committed batch through the same sink seam as the § A.8 op arm, and
        // routes `md.create` births through its `BirthDoor` (`DoorPlane` +
        // `ResidentDoor`).
        let sink = crate::delta_sink::RingSink::new(self.registry, &self.ws_path);
        // Observation unification (§ A.7 shares the § A.8 seam): the in-script
        // run() serves its bracket observations from the same resident memo.
        let cache = self.registry.domain_cache(&self.ws_path);
        let host = crate::run_op::RunHost {
            sink: &sink,
            fields: &crate::run_op::EMPTY_RUN_FIELDS,
            // The script entry carries no ambient today (like `fields`): a
            // birth an in-script run() commits resolves bare-door until the
            // script frame grows its own member.
            ambient: None,
            cache: Some(&cache),
        };
        // The clock stops while the run plane executes: admission was checked
        // above; the dispatch below — its walks, its child — is bounded by the
        // run plane's own `run.timeout_secs`, and its elapsed pushes the
        // script deadline forward so it never costs the caller's clock. The
        // run COUNT stays bounded by the kernel's run ceiling.
        let started = Instant::now();
        let row = crate::run_op::row_for_target(
            &self.ws,
            &self.ws_path,
            &target,
            &invocation,
            (!self.actor.is_empty()).then_some(self.actor.as_str()),
            self.now.as_deref(),
            &host,
        );
        self.deadline.set(self.deadline.get() + started.elapsed());
        self.acts.borrow_mut().push((
            self.reads_seen.get(),
            effects::trace::TraceEntry::Ran(effects::trace::RanEntry {
                page: page.to_owned(),
                line,
                row: row.clone(),
            }),
        ));
        Ok(row)
    }

    fn token_count_live(&mut self, text: &str) -> Result<i64, effects::EffectFault> {
        self.within_deadline("a live token_count")?;
        let refuse = |reason: String| effects::EffectFault { reason };
        let Some(endpoint) = &self.token_count_endpoint else {
            return Err(refuse(
                "token_count is unbound — this frame carried no `token_count_endpoint`, and \
                 the engine never counts tokens itself (the count is a harness API call)"
                    .to_owned(),
            ));
        };
        // The dial deadline caps at the REMAINING wall clock: the harness
        // verb may park up to its own waiter bound, and this call never
        // outlives the entry's budget.
        let remaining = self
            .deadline
            .get()
            .saturating_duration_since(Instant::now());
        token_count_dial(endpoint, text, remaining)
            .map_err(|reason| refuse(format!("token_count: {reason}")))
    }
}

/// One measurement over the harness endpoint's NDJSON wire: write the
/// consumer daemon's `token_count` verb frame — identityless, so the daemon
/// applies its optional-session default and picks the measuring instrument —
/// read the one `response` line, and answer `data.tokens`. Every failure is
/// a reason string for the effect fault; a lapsed read deadline names the
/// wall clock, because that is what bound it.
fn token_count_dial(
    endpoint: &str,
    text: &str,
    remaining: std::time::Duration,
) -> Result<i64, String> {
    use std::io::{BufRead, BufReader, Write};
    if remaining.is_zero() {
        return Err(
            "the script entry's wall clock elapsed before the measurement was sent".to_owned(),
        );
    }
    let stream = std::os::unix::net::UnixStream::connect(endpoint).map_err(|e| {
        format!("the measuring endpoint at {endpoint} did not answer the dial: {e}")
    })?;
    stream
        .set_read_timeout(Some(remaining))
        .and_then(|()| stream.set_write_timeout(Some(remaining)))
        .map_err(|e| format!("could not bound the endpoint call: {e}"))?;
    let mut frame = serde_json::json!({"type": "token_count", "text": text}).to_string();
    frame.push('\n');
    let mut writer = &stream;
    // DOCUMENTED-FLAT, and deliberately not the wedge tick: the bound here is
    // the script entry's REMAINING wall clock, which is a real budget — an
    // entry whose clock has run out must stop writing, not keep resuming. What
    // the flat bound owes is an honest message, and `text` is a whole record's
    // bytes, so a stalled drain is reachable: EAGAIN used to surface raw here
    // ("Resource temporarily unavailable (os error 35/11)"), reading like an
    // absent endpoint. The read arm below already names its clock; this one now
    // does too, and states the commit fact the read half cannot.
    writer.write_all(frame.as_bytes()).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            format!(
                "the script entry's wall clock elapsed while the measurement was still going out \
                 to {endpoint} — it is draining slowly or has stopped reading, not absent \
                 (the dial above succeeded). The frame never arrived whole, so no measurement \
                 was taken."
            )
        } else {
            format!("sending the measurement to {endpoint} failed: {e}")
        }
    })?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            "the script entry's wall clock elapsed while waiting for the endpoint's answer"
                .to_owned()
        } else {
            format!("reading the endpoint's answer failed: {e}")
        }
    })?;
    if line.is_empty() {
        return Err(format!(
            "the measuring endpoint at {endpoint} closed without answering"
        ));
    }
    let answer: Value = serde_json::from_str(&line).map_err(|e| {
        format!(
            "the endpoint's answer is not a JSON line ({e}): {}",
            line.trim()
        )
    })?;
    if let Some(error) = answer.get("error").and_then(Value::as_str)
        && !error.is_empty()
    {
        return Err(error.to_owned());
    }
    answer
        .get("data")
        .and_then(|d| d.get("tokens"))
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("the endpoint's answer carries no count: {}", line.trim()))
}

/// The §4.6 touch-set commit premises (run-plane amendment, 2026-08-15;
/// wire-contract § A.7): entry-vs-live verified at exactly the nodes this
/// attempt touched — every served read's file, every pattern expansion's
/// matched member, every armed target. Each premise claims the ENTRY world's
/// own leaf token, spelled under the entry fingerprint's identity, so the
/// door's §5.4 premise check IS the entry-vs-live verify, O(touch set). An
/// armed path absent at entry mints the `absent` premise (§5.6) — the birth
/// refuses if anything was born there since entry.
///
/// Not premised, by law: reads served from OUTSIDE the entry hash domain —
/// the fingerprint never covered those bytes (§12.1), exactly as before.
/// Stated limit: a read the program made of an ABSENT path is not in the
/// recording (only served faces are recorded), so foreign birth at a merely
/// LOOKED-AT empty path cannot refuse; the touch-set floor — the armed
/// writes — is always covered.
#[cfg(test)]
fn touch_premises(
    eval: &effects::ScriptEval,
    world: Entry<'_>,
    entry: &str,
) -> Result<Vec<wire_serve::guard::Premise>, MemberFault> {
    touch_premises_in(eval, world, entry, None)
}

fn touch_premises_in(
    eval: &effects::ScriptEval,
    world: Entry<'_>,
    entry: &str,
    ws: Option<&Path>,
) -> Result<Vec<wire_serve::guard::Premise>, MemberFault> {
    use wire_serve::guard::{Premise, PremiseValue};
    // The entry identity every premise token respells under: same hash law,
    // same domain generation as the entry fingerprint itself.
    let Some(identity) = model::parse_root(entry)
        .and_then(|p| p.position.checked_sub(1))
        .map(model::RootVersion::law2)
    else {
        // An unparseable entry token cannot mint premises; the commit then
        // rides the per-row CAS + the caller's own widening guard alone.
        return Ok(Vec::new());
    };
    let armed: Vec<String> = eval.content_paths();
    let mut ordered: Vec<&str> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for read in &eval.recording.reads {
        if seen.insert(read.path.as_str()) {
            ordered.push(&read.path);
        }
    }
    for expansion in &eval.recording.expansions {
        for member in &expansion.matched {
            if seen.insert(member.as_str()) {
                ordered.push(member);
            }
        }
    }
    for path in &armed {
        if seen.insert(path.as_str()) {
            ordered.push(path);
        }
    }
    let mut premises = Vec::new();
    for path in ordered {
        match world.leaf(path)? {
            Some(leaf) => premises.push(Premise {
                scope: Some(std::path::PathBuf::from(path)),
                value: PremiseValue::Token(identity.token(leaf).0),
            }),
            None if armed.iter().any(|a| a == path) => {
                // Only omit the `absent` premise for an existing regular file
                // genuinely OUTSIDE the hash domain (never for a concurrently
                // born in-domain file or leaf symlink at an absent in-domain
                // path, and failing closed on `Domain::load` error).
                let exists_outside_domain = ws.is_some_and(|root| {
                    let ws_root = fs::WorkspaceRoot(root.to_path_buf());
                    is_out_of_domain_regular_file(&ws_root, Path::new(path))
                });
                if !exists_outside_domain {
                    premises.push(Premise {
                        scope: Some(std::path::PathBuf::from(path)),
                        value: PremiseValue::Absent,
                    });
                }
            }
            // A served read outside the entry hash domain: never covered by
            // the fingerprint law, so it holds no premise.
            None => {}
        }
    }
    Ok(premises)
}

/// Touch-set premises plus the caller's own sugar/list as widening.
/// Pair faults that escaped decode refuse here, same teaching.
fn commit_premises(
    ws: &Path,
    request: &ScriptArgs,
    eval: &effects::ScriptEval,
    world: Entry<'_>,
    entry: &str,
) -> Result<(Option<wire::Root>, Vec<wire_serve::guard::Premise>), CommitLeg> {
    let (if_root, extra) = wire_serve::guard::lower_premises(
        request.if_root.clone(),
        request.scope.clone(),
        &request.guards,
    )
    .map_err(|error| {
        CommitLeg::Refused(Refusal::minted(
            Recovery::Fix,
            error
                .message
                .clone()
                .unwrap_or_else(|| format!("{:?}", error.code)),
        ))
    })?;
    let mut premises =
        touch_premises_in(eval, world, entry, Some(ws)).map_err(|fault| member_refusal(&fault))?;
    premises.extend(extra);
    Ok((if_root, premises))
}

fn borrow_script_pair(
    registry: &Registry,
    ws: &Path,
    paths: &[String],
    request: &ScriptArgs,
) -> Result<crate::registry::DoorPair, CommitLeg> {
    let started = Instant::now();
    fs::WriteLock::clear_last_busy_holder();
    registry
        .door_pair_within(ws, Some(crate::registry::DOOR_COOKIE_TIMEOUT), true)
        .map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::WouldBlock {
                ErrorCode::WorkspaceBusy
            } else {
                ErrorCode::IoError
            };
            let path = script_path_summary(paths);
            crate::server::log_refused_write(
                "script",
                &path,
                &ErrorBody::new(code),
                Rev::V3,
                started.elapsed(),
                Some(ws),
                crate::server::RefusedWriteMeta {
                    peer_pid: request.peer_pid,
                    actor: request.actor.as_deref().filter(|s| !s.is_empty()),
                },
            );
            if e.kind() == std::io::ErrorKind::WouldBlock {
                CommitLeg::Refused(Refusal::minted(
                    Recovery::Retry,
                    format!(
                        "the workspace's shared domain memo could not be prepared within this \
                         door's budget ({e}), so NO splice was issued — nothing was sent, \
                         nothing landed, no fingerprint advanced. retry: re-run the entry"
                    ),
                ))
            } else {
                CommitLeg::Refused(Refusal::minted(
                    Recovery::Env,
                    format!(
                        "the workspace's shared domain memo could not be prepared ({e}), so NO \
                         splice was issued — nothing was sent, nothing landed, no fingerprint \
                         advanced"
                    ),
                ))
            }
        })
}

/// The one guarded splice, issued daemon-side through the same choke-point
/// every wire splice takes — `Origin::Wire`, the ring advanced on a real
/// commit (this lane mints Deltas; the CLI put lane's row-12 gap does not
/// extend here).
///
/// The commit's authority is the §4.6 TOUCH SET ([`touch_premises`]), not
/// the whole-corpus entry fingerprint: a foreign write outside the touch set
/// no longer refuses; inside it refuses `fingerprint_mismatch` naming the
/// moved premise's scope (§5.7). The caller's own `if_fingerprint` rides
/// through as a WIDENING premise — strictest wins, never sufficient alone.
fn commit(
    registry: &Registry,
    ws: &Path,
    request: &ScriptArgs,
    eval: &effects::ScriptEval,
    world: Entry<'_>,
    entry: &str,
) -> CommitLeg {
    let paths = eval.content_paths();
    let (if_root, premises) = match commit_premises(ws, request, eval, world, entry) {
        Ok(pair) => pair,
        Err(leg) => return leg,
    };
    let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
    // The splice is a function call here, so a lost answer cannot happen —
    // except as a panic mid-splice, which is the same indeterminacy: caught,
    // spoken as `commit_unknown`, never an unwind through the connection
    // thread (`docs/run-plane.md` § A controlled failure exit SPEAKS).
    //
    // One armed path is the single §4.4 splice; N paths are the §4.4 SET form
    // (`splice.set`) — one sealed commit under the entry guard, per
    // run-plane.md § One COMMIT per attempt.
    // Entry borrow bounded like the wire arms' (card
    // `engine-splice-timeout-hits-rotation-seals`, review by `7f458d05`). Safe
    // on THIS seam precisely because a pure-transaction script is atomic: a
    // refusal here means nothing was issued, so re-submitting the identical
    // program is free. The live-effects seam is a different decision — its
    // `run()` effects have already fired and cannot be re-run — and is carded
    // separately, not bounded here.
    let (ring, cache) = match borrow_script_pair(registry, ws, &paths, request) {
        Ok(pair) => pair,
        Err(leg) => return leg,
    };
    let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache);
    let observe = || plane.observe();
    let commit_started = Instant::now();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let [path] = paths.as_slice() {
            let args = wire_serve::write::SpliceArgs {
                premises: premises.clone(),
                id: request.id,
                path: wire::Path(path.clone()),
                origin: wire_serve::guard::Origin::Wire,
                actor: request.actor.clone(),
                now: request.now.clone(),
                receipt: request.receipt.clone(),
                // The caller's own token stays a widening premise (§4.6) —
                // the engine's authority is the touch set above. Sugar
                // `scope` has been desugared into `premises`.
                if_root: if_root.clone(),
                dry: request.dry,
                force: false,
                edits: Vec::new(),
                plan_edits: eval.armed.iter().map(|armed| armed.edit.clone()).collect(),
                pin: None,
                fields: std::collections::BTreeMap::default(),
            };
            let sql_world = crate::mw_sql::ResidentSql::new(registry, ws, &cache);
            wire_serve::write::splice(
                &ws_root,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: Some(&sql_world),
                    feed: Some(&plane),
                }),
            )
        } else {
            let args = wire_serve::write::SpliceSetArgs {
                premises: premises.clone(),
                id: request.id,
                files: set_files(&paths, &eval.armed),
                origin: wire_serve::guard::Origin::Wire,
                actor: request.actor.clone(),
                now: request.now.clone(),
                receipt: request.receipt.clone(),
                // Caller widening only — the touch set is the authority.
                if_root: if_root.clone(),
                dry: request.dry,
                force: false,
            };
            wire_serve::write::splice_set_with_cache(
                &ws_root,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: None,
                    feed: Some(&plane),
                }),
            )
        }
    }));
    let Ok(outcome) = caught else {
        return CommitLeg::Unknown(lost_commit(request.dry));
    };
    match outcome {
        Ok(out) => {
            // The sink recorded any committed frame inside the flock
            // (`SeqSink::committed`) — nothing to advance here.
            let raw = v3_body_raw(&out.body);
            if request.dry {
                CommitLeg::Rehearsal(raw)
            } else {
                CommitLeg::Response(raw)
            }
        }
        Err(error) => {
            log_script_commit_refusal(ws, &paths, request, &error, commit_started.elapsed());
            let raw = v3_error_raw(&error);
            if matches!(error.code, ErrorCode::RootMismatch) {
                CommitLeg::Conflict(raw)
            } else {
                CommitLeg::Refused(refusal_of(&raw))
            }
        }
    }
}

fn log_script_commit_refusal(
    ws: &Path,
    paths: &[String],
    request: &ScriptArgs,
    error: &ErrorBody,
    elapsed: std::time::Duration,
) {
    let path = script_path_summary(paths);
    crate::server::log_refused_write(
        "script",
        &path,
        error,
        Rev::V3,
        elapsed,
        Some(ws),
        crate::server::RefusedWriteMeta {
            peer_pid: request.peer_pid,
            actor: request.actor.as_deref().filter(|s| !s.is_empty()),
        },
    );
}

/// The armed list grouped into §4.4 set members: one entry per distinct
/// content path in first-arm order, each carrying its own rows in arm order.
fn set_files(paths: &[String], armed: &[ArmedEdit]) -> Vec<wire::SpliceFile> {
    paths
        .iter()
        .map(|p| wire::SpliceFile {
            path: wire::Path(p.clone()),
            edits: Vec::new(),
            plan_edits: armed
                .iter()
                .filter(|a| a.path == *p)
                .map(|a| a.edit.clone())
                .collect(),
        })
        .collect()
}

/// The engine-minted refusal for a commit whose outcome is NOT KNOWN — the
/// in-process analog of a lost answer (the splice panicked mid-flight). The
/// class splits on `dry` exactly as the CLI lane's `lost_answer` does.
fn lost_commit(dry: bool) -> Refusal {
    if dry {
        return Refusal::minted(
            Recovery::Retry,
            "the commit leg panicked mid-splice. This was a DRY run — it rehearses everything \
             except disk, so nothing could have been committed and the workspace is unchanged. \
             retry: re-run the same script, a rehearsal writes nothing",
        );
    }
    Refusal::minted(
        Recovery::Resync,
        "the commit leg panicked mid-splice. The splice was ISSUED, so whether the workspace \
         carries this run is UNKNOWN. resync: re-read and re-plan, never resend, because a \
         resend writes twice",
    )
}

/// The §4.4 splice response body, serialized in the v3 vocabulary — the SAME
/// bytes a v3 wire client would have received, so the two lanes' traces embed
/// one spelling. The projection is the one implementation (`rev.rs`), reached
/// through a throwaway frame.
fn v3_body_raw(body: &ResponseBody) -> Box<RawValue> {
    let mut frame = json!({
        "id": Value::Null,
        "ok": true,
        "body": serde_json::to_value(body).expect("a splice body serializes"),
    });
    wire_serve::rev::project_response(&mut frame);
    RawValue::from_string(frame["body"].to_string()).expect("projected body is JSON")
}

/// A §8 error body in the v3 vocabulary, as raw bytes for the conflict leg.
fn v3_error_raw(error: &ErrorBody) -> Box<RawValue> {
    let mut frame = json!({
        "id": Value::Null,
        "ok": false,
        "error": serde_json::to_value(error).expect("an error body serializes"),
    });
    wire_serve::rev::project_response(&mut frame);
    RawValue::from_string(frame["error"].to_string()).expect("projected error is JSON")
}

/// The wire's refusal triple off the projected error bytes — the same read
/// the CLI lane performs on the frame it receives, so the two lanes classify
/// one refusal one way.
fn refusal_of(error: &RawValue) -> Refusal {
    let parsed: Option<Value> = serde_json::from_str(error.get()).ok();
    let field = |name: &str| -> Option<String> {
        parsed
            .as_ref()
            .and_then(|e| e.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let code = field("code");
    let recovery = field("recovery")
        .and_then(|class| serde_json::from_value::<Recovery>(Value::String(class)).ok())
        .or_else(|| {
            code.as_ref().and_then(|code| {
                serde_json::from_value::<ErrorCode>(Value::String(code.clone()))
                    .ok()
                    .map(ErrorCode::recovery)
            })
        });
    let reason = field("message").unwrap_or_else(|| error.get().to_owned());
    Refusal {
        code,
        recovery,
        reason,
    }
}

/// Thread each armed row's CAS token from the ENTRY world, unconditionally —
/// the CAS relaxation (ruling 2026-08-13, dissolves the write-follows-read
/// license): no read ritual gates a row, the value is the entry state's own
/// (file rev for `set_property`, the section's node rev for `append`), and an
/// overlay rev is never a token by construction — this function consults only
/// the entry document (its root rev and the toc rows the entry toc face is
/// built from), so a rev naming bytes no disk carried cannot be minted.
///
/// Consistency does not ride these tokens: the commit carries `if_root` = the
/// entry fingerprint, and a world that moved since entry refuses there (§5.1,
/// checked first) before any row's rev is compared. On an unmoved world every
/// threaded token matches by construction — the tokens exist to satisfy the
/// unchanged wire guard, one law for every door, while the author writes
/// rev-free (put parity: append cannot clobber; a destructive row is guarded
/// by the entry-fingerprint snapshot the engine already holds).
///
/// A target the entry state cannot name (an absent section, an unloadable
/// path) threads nothing and meets the engine's own target-class refusal at
/// the splice.
///
/// # Errors
/// A member of the entry generation that cannot be leased: threading nothing
/// for it would issue the row without the entry's token.
#[cfg(test)]
fn thread_entry(
    armed: &[ArmedEdit],
    world: Entry<'_>,
    ws: &fs::WorkspaceRoot,
    root: &wire::Root,
) -> Result<Vec<ArmedEdit>, MemberFault> {
    thread_entry_with_unhashed(armed, world, ws, root, &std::collections::BTreeMap::new())
}

fn thread_entry_with_unhashed(
    armed: &[ArmedEdit],
    world: Entry<'_>,
    ws: &fs::WorkspaceRoot,
    root: &wire::Root,
    unhashed_reads: &std::collections::BTreeMap<String, model::Document>,
) -> Result<Vec<ArmedEdit>, MemberFault> {
    armed
        .iter()
        .map(|arm| {
            let mut arm = arm.clone();
            match &mut arm.edit {
                // Both frontmatter rows carry the same file-grain token, so
                // they thread identically — a retire that threaded differently
                // from the set it undoes would be two laws over one key.
                PlanEdit::SetProperty {
                    rev: rev @ None, ..
                }
                | PlanEdit::RemoveProperty {
                    rev: rev @ None, ..
                } => {
                    // The toc face's `rev` is the document root's rev
                    // (`wire_serve::read::toc`'s `file_rev`), read here
                    // without building the face.
                    *rev = entry_doc_with_unhashed(world, ws, &arm.path, unhashed_reads, |doc| {
                        doc.root.node_rev.0.clone()
                    })?;
                }
                PlanEdit::Append {
                    hpath,
                    rev: rev @ None,
                    ..
                } => {
                    *rev = entry_doc_with_unhashed(world, ws, &arm.path, unhashed_reads, |doc| {
                        entry_row_rev(doc, &arm.path, root, hpath)
                    })?
                    .flatten();
                }
                _ => {}
            }
            Ok(arm)
        })
        .collect()
}

/// The §4.1 toc face of `path` at the ENTRY state — the one builder the host
/// serves an entry read from, so a threaded token equals what an entry read
/// served, by construction ([`thread_entry`] reads the same document through
/// [`entry_doc`] and the same toc rows).
///
/// # Errors
/// `path` is a member of the entry generation and cannot be leased.
#[cfg(test)]
fn entry_toc(
    world: Entry<'_>,
    ws: &fs::WorkspaceRoot,
    root: &wire::Root,
    path: &str,
) -> Result<Option<TocFacts>, MemberFault> {
    entry_doc(world, ws, path, |doc| toc_facts_of(doc, path, root))
}

/// One value of `path`'s document at the ENTRY state. An out-of-domain
/// target values from the live disk file (§12.1: a guarded write's CAS token
/// for an out-of-domain page is mintable at the read door like any other) —
/// the same single-file load `doc_for` serves its reads from, and the same
/// file the commit's own guards resolve against.
///
/// # Errors
/// `path` is a member of the entry generation and cannot be leased.
#[cfg(test)]
fn entry_doc<T>(
    world: Entry<'_>,
    ws: &fs::WorkspaceRoot,
    path: &str,
    read: impl Fn(&model::Document) -> T,
) -> Result<Option<T>, MemberFault> {
    entry_doc_with_unhashed(world, ws, path, &std::collections::BTreeMap::new(), read)
}

/// Whether `rel` is a regular file on disk that sits OUTSIDE the workspace's
/// hash domain (dot-dir, ignore-rule-pruned dir, symlinked ancestor, or
/// non-`.md`). Fails closed (`false`) on missing/unreadable metadata, leaf
/// symlinks (e.g. a concurrently created `born.md -> real.md`), confinement
/// escapes, `Domain::load` errors, or any in-domain regular file.
fn is_out_of_domain_regular_file(ws: &fs::WorkspaceRoot, rel: &Path) -> bool {
    let Some(rel_str) = rel.to_str() else {
        return false;
    };
    if !addr::confined(rel_str) {
        return false;
    }
    let abs = ws.0.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&abs) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(dom) = fs::domain::Domain::load(ws) else {
        return false;
    };
    !fs::tree_holds_file(ws, &dom, rel)
}

fn entry_doc_with_unhashed<T>(
    world: Entry<'_>,
    ws: &fs::WorkspaceRoot,
    path: &str,
    unhashed_reads: &std::collections::BTreeMap<String, model::Document>,
    read: impl Fn(&model::Document) -> T,
) -> Result<Option<T>, MemberFault> {
    if let Some(value) = model::catalog::read(world.catalog, path, &read)? {
        return Ok(Some(value));
    }
    if !addr::confined(path) {
        return Ok(None);
    }
    let rel = Path::new(path);
    // Fail closed on Domain::load error or any in-domain regular file / leaf
    // symlink at an in-domain path: an absent in-domain path must NEVER thread
    // a rev from `unhashed_reads` or a live `load_doc` fallback.
    let Ok(dom) = fs::domain::Domain::load(ws) else {
        return Ok(None);
    };
    if fs::tree_holds_file(ws, &dom, rel) {
        return Ok(None);
    }
    if std::fs::symlink_metadata(ws.0.join(rel)).is_ok_and(|meta| meta.file_type().is_symlink())
        && dom.contains(rel)
    {
        return Ok(None);
    }
    if let Some(doc) = unhashed_reads.get(path) {
        return Ok(Some(read(doc)));
    }
    if !is_out_of_domain_regular_file(ws, rel) {
        return Ok(None);
    }
    Ok(wire_serve::load_doc(ws, &wire::Path(path.to_owned()))
        .ok()
        .map(|doc| read(&doc)))
}

/// The rev of the toc row an armed append addresses, matched as
/// [`effects::TocEntry::addresses`] matches: a row that carries its segments
/// on them alone, so its joined spelling is never rendered; a row without
/// segments through the face's own entry.
fn entry_row_rev(
    doc: &model::Document,
    path: &str,
    root: &wire::Root,
    hpath: &[wire::HpathSeg],
) -> Option<String> {
    let ResponseBody::Toc { nodes, .. } =
        wire_serve::read::toc(doc, &wire::Path(path.to_owned()), root)
    else {
        unreachable!("wire_serve::read::toc answers a Toc body");
    };
    nodes
        .iter()
        .find(|node| match node.hpath.as_deref() {
            Some(segs) if !segs.is_empty() => effects::segs_address(segs, hpath),
            _ => toc_entry(node).is_some_and(|entry| entry.addresses(hpath)),
        })
        .map(|node| node.node_rev.0.clone())
}

/// Build the script-face [`TocFacts`] from one document — the daemon-side twin
/// of the wire client's composition, built from the same serve arms
/// (`wire_serve::read::{toc, read_props}` equivalents) so the face bytes agree
/// across lanes: rev = the served `file_rev`, `fm` decoded per § A.6, toc rows
/// as `/`-joined hpaths (what `ReadSel::parse` splits again) or `^anchor`,
/// words = the composed read's own count.
fn toc_facts_of(doc: &model::Document, path: &str, root: &wire::Root) -> TocFacts {
    let body = wire_serve::read::toc(doc, &wire::Path(path.to_owned()), root);
    let ResponseBody::Toc {
        file_rev, nodes, ..
    } = body
    else {
        unreachable!("wire_serve::read::toc answers a Toc body");
    };
    let toc = nodes.iter().filter_map(toc_entry).collect();
    let fm = wire_serve::read::props_of(doc)
        .into_iter()
        .map(|prop| (prop.key, prop.value))
        .collect();
    TocFacts {
        rev: file_rev.0,
        fm,
        toc,
        words: wire_serve::read::words_of(doc),
    }
}

/// One script-face toc row: the `/`-joined spelling, the anchor, the rev and
/// the raw segments; `None` for a row with neither a heading nor an anchor.
fn toc_entry(node: &wire::TocNode) -> Option<TocEntry> {
    let anchor = node.anchor.as_ref().map(|id| format!("^{id}"));
    let section = match &node.hpath {
        Some(hpath) => hpath
            .iter()
            .map(|seg| &*seg.h)
            .collect::<Vec<_>>()
            .join("/"),
        None => anchor.clone()?,
    };
    Some(TocEntry {
        section,
        anchor,
        rev: node.node_rev.0.clone(),
        // The raw segments behind the joined spelling — the feedable
        // machine address (D-1), `n` carried when the wire minted one.
        hpath: node.hpath.clone().unwrap_or_default(),
    })
}

/// The entry world plus the program's own armed overlay — the § A.7 read
/// seam. A domain member serves under its entry lease: no locks, no passes,
/// and no disk while its body is resident. An out-of-domain path serves from
/// a live single-file disk load (§12.1).
struct EntryWorldHost<'w> {
    entry: Entry<'w>,
    root: wire::Root,
    /// The workspace directory — the §12.1 fallback loads from it.
    ws: fs::WorkspaceRoot,
    deadline: Instant,
    actor: String,
    /// The overlay document for the ONE armed content path, cached by armed
    /// count (the armed list is append-only and single-path by the arm law).
    overlay: Option<(String, usize, model::Document)>,
    /// First live document loaded during this attempt for each out-of-domain
    /// path, so `thread_entry_with_unhashed` threads the rev the program
    /// actually saw instead of re-reading disk after eval.
    unhashed_reads: std::cell::RefCell<std::collections::BTreeMap<String, model::Document>>,
}

impl EntryWorldHost<'_> {
    /// Wall site 2: every read builtin checks the clock before serving.
    fn within_deadline(&self, path: &str, section: Option<&str>) -> Result<(), ReadFault> {
        if Instant::now() > self.deadline {
            return Err(ReadFault {
                path: path.to_owned(),
                section: section.map(ToOwned::to_owned),
                reason: "the script entry's wall clock elapsed — the attempt is over budget; \
                         nothing was committed"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// Compute over the ENTRY document for `path`: the pinned corpus first,
    /// lent under an interactive lease for this one computation; the unserved
    /// condition as a fault; then the §12.1 addressability fallback — a real
    /// file under the root but outside the hash domain serves from a
    /// single-file LIVE disk load (the same `load_doc` the daemon's read doors
    /// and the write path run, so all lanes agree on what a path serves).
    /// Out-of-domain reads sit outside the pin and outside the stand-still
    /// guarantee exactly as the fingerprint never covered them. A member the
    /// pinned corpus cannot lend is a fault and never that fallback: the
    /// workspace file may be newer than the entry.
    fn with_entry_doc<T>(
        &self,
        path: &str,
        fault: &dyn Fn(String) -> ReadFault,
        read: impl FnOnce(&model::Document) -> Result<T, ReadFault>,
    ) -> Result<T, ReadFault> {
        let mut read = Some(read);
        match model::catalog::read(self.entry.catalog, path, |doc| {
            (read.take().expect("one lease, one read"))(doc)
        }) {
            Ok(Some(answer)) => return answer,
            Ok(None) => {}
            Err(member) => return Err(fault(member_reason(&member))),
        }
        let read = read.expect("a nonmember was never lent");
        if let Some(condition) = self.entry.unserved.get(path) {
            // The §8 CODE leads, exactly as `walk_op`'s own unserved arm spells
            // it. Not decoration: until card
            // `script-door-commit-premise-world-grain-vs-touch-set` the CLI
            // lane's reads crossed the wire, so this refusal reached an operator
            // as a typed `invalid_utf8` FRAME and a consumer could grep the
            // code. One lane later every script read is served here, and a
            // condition rendered as bare prose would have dropped that code for
            // every caller — the capability loss a lane change makes most
            // quietly. Measured: `script_poison_corpus.rs`
            // § `a_script_read_of_the_poison_member_faults_naming_the_file`
            // reddened on the prose form.
            return Err(fault(format!(
                "invalid_utf8: {path} is in the hash domain but serves no spans ({condition})"
            )));
        }
        // Refuse any non-confined path (`./doc.md`, `sub/../born.md`, `/etc/hosts`)
        // before touching disk: `load_doc` does not check confinement and
        // `tree_holds_file` rejects `CurDir` segments. For confined paths absent
        // from `entry.catalog`, only genuinely out-of-domain regular files serve
        // live under §12.1.
        if !addr::confined(path) {
            return Err(fault(format!(
                "file_not_found: path {path} is not confined to the workspace root"
            )));
        }
        let rel = Path::new(path);
        if std::fs::symlink_metadata(self.ws.0.join(rel)).is_ok()
            && !is_out_of_domain_regular_file(&self.ws, rel)
        {
            return Err(fault(format!(
                "file_not_found: no file at {path} under the workspace root"
            )));
        }
        let doc = wire_serve::load_doc(&self.ws, &wire::Path(path.to_owned()))
            .map_err(|e| fault(error_text(&e)))?;
        let out = read(&doc);
        self.unhashed_reads
            .borrow_mut()
            .entry(path.to_owned())
            .or_insert(doc);
        out
    }

    /// Compute over the document a read of `path` serves: the entry doc (or
    /// its §12.1 disk-load fallback), or — when the program itself armed
    /// edits on `path` — that base with those edits applied, in arm order
    /// (read-your-own-writes). What you read is what is hashed: the overlay
    /// document's revs are minted from the overlay bytes. The overlay is
    /// built under the entry lease and outlives it as the attempt's own copy.
    fn with_doc<T>(
        &mut self,
        path: &str,
        section: Option<&str>,
        armed: &[ArmedEdit],
        read: impl FnOnce(&model::Document) -> Result<T, ReadFault>,
    ) -> Result<T, ReadFault> {
        let fault = |reason: String| ReadFault {
            path: path.to_owned(),
            section: section.map(ToOwned::to_owned),
            reason,
        };
        let rows: Vec<&ArmedEdit> = armed.iter().filter(|a| a.path == path).collect();
        if rows.is_empty() {
            return self.with_entry_doc(path, &fault, read);
        }
        let cached = self
            .overlay
            .as_ref()
            .is_some_and(|(p, count, _)| p == path && *count == rows.len());
        if !cached {
            let doc = self.with_entry_doc(path, &fault, |base| {
                overlay_doc(base, path, &rows).map_err(fault)
            })?;
            self.overlay = Some((path.to_owned(), rows.len(), doc));
        }
        read(&self.overlay.as_ref().expect("just cached").2)
    }
}

/// Render a §8 error body the way this lane's read faults read: the message
/// when the frame carries one (load refusals open with their own code), else
/// the code token with the cause when one exists.
fn error_text(error: &ErrorBody) -> String {
    if let Some(message) = &error.message {
        return message.clone();
    }
    let code = serde_json::to_value(error.code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{:?}", error.code));
    match &error.cause {
        Some(cause) => format!("{code}: {cause}"),
        None => code,
    }
}

/// Apply the program's own armed rows to the entry document — the dry
/// pipeline in memory: lower → validate → candidate, one reparse, no disk.
/// A row set that cannot apply to the entry state has no overlay content to
/// serve, so the read refuses naming the first refusing law (the commit
/// would meet the same refusal from the engine's own mouth).
fn overlay_doc(
    base: &model::Document,
    path: &str,
    rows: &[&ArmedEdit],
) -> Result<model::Document, String> {
    let plan: Vec<PlanEdit> = rows.iter().map(|row| row.edit.clone()).collect();
    wire_serve::write::overlay_candidate(base, &wire::Path(path.to_owned()), &plan).map_err(
        |error| {
            format!(
                "the armed edits cannot apply to the entry state — the commit would meet                  this same refusal: {}",
                error
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("{:?}", error.code))
            )
        },
    )
}

impl ScriptHost for EntryWorldHost<'_> {
    fn toc(&mut self, path: &str, armed: &[ArmedEdit]) -> Result<TocFacts, ReadFault> {
        self.within_deadline(path, None)?;
        let root = self.root.clone();
        self.with_doc(path, None, armed, |doc| Ok(toc_facts_of(doc, path, &root)))
    }

    fn cat(
        &mut self,
        path: &str,
        section: &ReadSel,
        armed: &[ArmedEdit],
    ) -> Result<SecFacts, ReadFault> {
        let display = section.display();
        self.within_deadline(path, Some(&display))?;
        let fault = |reason: String| ReadFault {
            path: path.to_owned(),
            section: Some(display.clone()),
            reason,
        };
        // The kernel's `section=` boundary already parsed the one selector
        // grammar; the shared resolver serves it — the dewey lane is served
        // here too, under the read-alignment law: one
        // `selector_matches` resolution, every door.
        self.with_doc(path, Some(&display), armed, |doc| {
            let sec = wire_serve::read::selector_to_secref(doc, section).map_err(fault)?;
            match wire_serve::read::cat(doc, Some(sec)) {
                Ok(ResponseBody::Cat {
                    content, node_rev, ..
                }) => Ok(SecFacts {
                    text: content,
                    rev: node_rev.0,
                }),
                Ok(_) => unreachable!("wire_serve::read::cat answers a Cat body"),
                Err(error) => Err(fault(
                    error
                        .message
                        .clone()
                        .unwrap_or_else(|| format!("{:?}", error.code)),
                )),
            }
        })
    }

    fn actor(&self) -> &str {
        &self.actor
    }
}

#[cfg(test)]
mod tests {
    //! The module-grain pins the wire harness cannot reach deterministically:
    //! mid-program foreign-edit invisibility (no interleave point exists over
    //! one socket), entry-rev-vs-overlay-rev threading, and the read-site
    //! wall clock. The wire-grain laws live in `tests/script_op.rs`.

    use super::*;
    use crate::state::StateStore;
    use effects::ScriptRecording;
    use std::fs::{create_dir_all, write};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    const DOC: &str = "---\nstatus: open\n---\n# Alpha\n\none two three\n";

    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    fn seeded_ws(home: &Path) -> PathBuf {
        let ws = home.join("ws");
        create_dir_all(&ws).unwrap();
        write(ws.join("doc.md"), DOC).unwrap();
        std::fs::canonicalize(&ws).unwrap()
    }

    fn pinned_world(registry: &Registry, ws: &Path) -> (Arc<WorkspaceEngine>, wire::Root) {
        registry.warm_or_build(ws).expect("entry pass");
        let world = registry.engine_snapshot(ws).expect("pinned world");
        let root = wire::Root(world.at_fingerprint.0.clone());
        (world, root)
    }

    fn host_of<'w>(
        world: &'w Arc<WorkspaceEngine>,
        root: &wire::Root,
        ws: &Path,
        deadline: Instant,
    ) -> EntryWorldHost<'w> {
        host_over(Entry::of(world), root, ws, deadline)
    }

    fn host_over<'w>(
        entry: Entry<'w>,
        root: &wire::Root,
        ws: &Path,
        deadline: Instant,
    ) -> EntryWorldHost<'w> {
        EntryWorldHost {
            entry,
            root: root.clone(),
            ws: fs::WorkspaceRoot(ws.to_path_buf()),
            deadline,
            actor: String::new(),
            overlay: None,
            unhashed_reads: std::cell::RefCell::new(std::collections::BTreeMap::new()),
        }
    }

    /// [`entry_toc`] over a resident engine, whose leases cannot fault.
    fn entry_toc_of(
        world: &WorkspaceEngine,
        ws: &fs::WorkspaceRoot,
        root: &wire::Root,
        path: &str,
    ) -> Option<TocFacts> {
        entry_toc(Entry::of(world), ws, root, path).expect("a resident member is lent")
    }

    /// [`thread_entry`] over a resident engine, whose leases cannot fault.
    fn thread_of(
        armed: &[ArmedEdit],
        world: &WorkspaceEngine,
        ws: &fs::WorkspaceRoot,
        root: &wire::Root,
    ) -> Vec<ArmedEdit> {
        thread_entry(armed, Entry::of(world), ws, root).expect("a resident member is lent")
    }

    /// The seam's entry-generation half over a fixture whose bodies can be
    /// made unleasable: `doc.md` at its entry bytes, while the workspace file
    /// already holds NEWER bytes. Anything that serves the newer heading left
    /// the entry world.
    const NEWER: &str = "---\nstatus: moved\n---\n# Newer\n\nfour five\n";

    fn unleasable_ws(home: &Path) -> PathBuf {
        let ws = seeded_ws(home);
        write(ws.join("doc.md"), NEWER).unwrap();
        ws
    }

    fn append_on_doc() -> Vec<ArmedEdit> {
        vec![ArmedEdit {
            path: "doc.md".to_owned(),
            edit: PlanEdit::Append {
                hpath: vec![wire::HpathSeg {
                    h: "Alpha".into(),
                    n: None,
                }],
                body: "more\n".to_owned(),
                rev: None,
            },
            line: 1,
            depth: 0,
        }]
    }

    /// A member the entry generation knows and cannot lend is a read fault of
    /// the attempt, its §8 code leading — and never the §12.1 disk load,
    /// which here would serve a page newer than the entry.
    #[test]
    fn a_member_the_entry_cannot_lend_faults_the_read_and_never_serves_the_live_file() {
        use crate::entry_fixture::{Entry as Unleasable, Fault, docs};
        let tmp = tempfile::tempdir().unwrap();
        let ws = unleasable_ws(tmp.path());
        let docs = docs(&[("doc.md", DOC)]);
        let world = Unleasable::new(&docs);
        let (unserved, leaves) = (std::collections::BTreeMap::new(), model::Leaves::new());
        let entry = Entry {
            catalog: &world,
            unserved: &unserved,
            leaves: &leaves,
        };
        let root = wire::Root("b3b:entry".to_owned());
        let mut host = host_over(entry, &root, &ws, Instant::now() + Duration::from_secs(7));

        let served = host.toc("doc.md", &[]).expect("a lendable member serves");
        assert_eq!(
            served.toc[0].section, "Alpha",
            "the entry bytes, not the file"
        );
        assert_eq!(
            (world.reads(), world.scans()),
            (1, 0),
            "a script read is an interactive lease"
        );

        for (fault, code) in [
            (Fault::Backing, "io_error: "),
            (Fault::Transient, "workspace_busy: "),
        ] {
            world.fail(fault);
            let toc = host
                .toc("doc.md", &[])
                .expect_err("the member cannot be lent");
            assert!(toc.reason.starts_with(code), "{fault:?}: {}", toc.reason);
            assert!(toc.reason.contains("doc.md"), "{fault:?}: {}", toc.reason);
            let cat = host
                .cat("doc.md", &ReadSel::parse("Alpha"), &[])
                .expect_err("the member cannot be lent");
            assert!(cat.reason.starts_with(code), "{fault:?}: {}", cat.reason);
            // Read-your-own-writes needs the same entry base.
            let armed = append_on_doc();
            let overlay = host
                .toc("doc.md", &armed)
                .expect_err("no entry base, no overlay");
            assert!(
                overlay.reason.starts_with(code),
                "{fault:?}: {}",
                overlay.reason
            );
        }
    }

    /// Threading values a rev-less row from the entry world. When that member
    /// cannot be lent the commit is refused before anything is issued: a row
    /// threaded from the workspace file would carry a NEWER page's token, and
    /// a row threaded with nothing would be issued unguarded.
    #[test]
    fn threading_refuses_the_commit_when_the_entry_member_cannot_be_lent() {
        use crate::entry_fixture::{Entry as Unleasable, Fault, docs};
        let tmp = tempfile::tempdir().unwrap();
        let ws = unleasable_ws(tmp.path());
        let docs = docs(&[("doc.md", DOC)]);
        let world = Unleasable::new(&docs);
        let (unserved, leaves) = (std::collections::BTreeMap::new(), model::Leaves::new());
        let entry = Entry {
            catalog: &world,
            unserved: &unserved,
            leaves: &leaves,
        };
        let root = wire::Root("b3b:entry".to_owned());
        let ws_root = ws_root_of(&ws);

        let threaded = thread_entry(&append_on_doc(), entry, &ws_root, &root).unwrap();
        let PlanEdit::Append { rev: Some(rev), .. } = &threaded[0].edit else {
            panic!("a lendable member threads its entry rev");
        };
        assert_ne!(rev, "");

        for (fault, recovery, code) in [
            (Fault::Backing, Recovery::Env, "io_error: "),
            (Fault::Transient, Recovery::Retry, "workspace_busy: "),
        ] {
            world.fail(fault);
            let refused = thread_entry(&append_on_doc(), entry, &ws_root, &root)
                .expect_err("an unlendable member threads nothing AND refuses");
            assert_eq!(refused.path, "doc.md");
            let CommitLeg::Refused(refusal) = member_refusal(&refused) else {
                panic!("a member fault refuses the commit");
            };
            assert_eq!(refusal.recovery, Some(recovery), "{fault:?}");
            assert!(
                refusal.reason.starts_with(code),
                "{fault:?}: {}",
                refusal.reason
            );
        }
    }

    /// The commit's touch-set premises are the entry generation's leaf
    /// digests: metadata, so valuing them leases no body — an unleasable
    /// member still premises its entry leaf.
    #[test]
    fn touch_premises_are_entry_leaves_and_lease_no_body() {
        use crate::entry_fixture::{Entry as Unleasable, Fault, docs};
        let docs = docs(&[("doc.md", DOC)]);
        let world = Unleasable::new(&docs);
        world.fail(Fault::Backing);
        let unserved = std::collections::BTreeMap::new();
        let leaves =
            model::Leaves::from([(PathBuf::from("doc.md"), model::leaf_digest(DOC.as_bytes()))]);
        let entry = Entry {
            catalog: &world,
            unserved: &unserved,
            leaves: &leaves,
        };
        let token = model::RootVersion::law2(7)
            .token(model::leaf_digest(b"any world"))
            .0;
        let eval = eval_of(append_on_doc(), ScriptRecording::default());
        let premises = touch_premises(&eval, entry, &token).expect("metadata cannot fault");
        assert_eq!(premises.len(), 1);
        assert_eq!(premises[0].scope.as_deref(), Some(Path::new("doc.md")));
        assert!(matches!(
            premises[0].value,
            wire_serve::guard::PremiseValue::Token(_)
        ));
        assert_eq!(
            (world.reads(), world.scans()),
            (0, 0),
            "a premise pins no body"
        );
    }

    /// What makes the leaf set a sound premise source: for every served
    /// member it is the digest of exactly the bytes a read of it serves.
    #[test]
    fn the_entry_leaf_set_is_the_digest_of_the_served_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        write(ws.join("other.md"), "# Other\n\nbody\n").unwrap();
        let (world, _root) = pinned_world(&registry, &ws);
        assert!(world.eager_docs().unwrap().len() >= 2);
        for (path, doc) in world.eager_docs().unwrap() {
            assert_eq!(
                Entry::of(&world).leaf(path).unwrap(),
                Some(model::leaf_digest(doc.raw.as_bytes())),
                "{path}"
            );
            assert!(world.leaves.contains_key(Path::new(path)), "{path}");
        }
    }

    /// The entry-world law, both halves: a foreign disk edit AFTER entry is
    /// invisible to the program's reads (they serve the pinned entry state),
    /// and the commit's §5.1 guard runs against the LIVE world — the same
    /// foreign edit refuses the splice, so nothing lands on a moved world.
    #[test]
    fn a_foreign_edit_after_entry_is_invisible_to_reads_and_refuses_the_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);

        // The foreign edit lands on disk between entry and the first read.
        write(ws.join("doc.md"), DOC.replace("open", "parked")).unwrap();

        // Read half: the entry world serves the ENTRY bytes.
        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        let face = host.toc("doc.md", &[]).expect("entry world serves");
        assert_eq!(
            face.fm.get("status").map(String::as_str),
            Some("open"),
            "a foreign mid-program change is invisible: reads span ONE state"
        );

        // Commit half: the §5.1 guard folds the LIVE world under the flock.
        let args = wire_serve::write::SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path("doc.md".to_owned()),
            origin: wire_serve::guard::Origin::Wire,
            actor: None,
            now: None,
            receipt: None,
            if_root: Some(root.clone()),
            dry: false,
            force: false,
            edits: Vec::new(),
            plan_edits: vec![PlanEdit::SetProperty {
                key: "status".to_owned(),
                value: "done".to_owned(),
                rev: Some(face.rev.clone()),
            }],
            pin: None,
            fields: std::collections::BTreeMap::default(),
        };
        let ws_root = fs::WorkspaceRoot(ws.clone());
        let refused = wire_serve::write::splice(&ws_root, None, &args, &[], None)
            .expect_err("a moved world refuses the commit");
        assert!(
            matches!(refused.code, ErrorCode::RootMismatch),
            "the §5.1 world guard, checked first: {refused:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            DOC.replace("open", "parked"),
            "nothing landed — the foreign state stands untouched"
        );
    }

    /// The entry-rev law under the CAS relaxation (ruling 2026-08-13): the
    /// value is the entry world's, and no license gates it — a row whose
    /// target the attempt never read threads the ENTRY rev all the same, at
    /// its own grain (file rev for `set_property`, node rev for `append`).
    /// An overlay rev is never a CAS token by construction: threading consults
    /// only the entry toc, so a token naming bytes no disk carried cannot be
    /// minted here.
    #[test]
    fn threading_values_from_the_entry_world_without_a_license() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);
        let entry = entry_toc_of(&world, &fs::WorkspaceRoot(ws.clone()), &root, "doc.md")
            .expect("doc in world");
        let alpha_rev = entry
            .toc
            .iter()
            .find(|row| row.section == "Alpha")
            .expect("the seeded section")
            .rev
            .clone();

        let armed = vec![
            ArmedEdit {
                path: "doc.md".to_owned(),
                edit: PlanEdit::SetProperty {
                    key: "status".to_owned(),
                    value: "done".to_owned(),
                    rev: None,
                },
                line: 2,
                depth: 0,
            },
            ArmedEdit {
                path: "doc.md".to_owned(),
                edit: PlanEdit::Append {
                    hpath: vec![wire::HpathSeg {
                        h: "Alpha".into(),
                        n: None,
                    }],
                    body: "four\n".to_owned(),
                    rev: None,
                },
                line: 3,
                depth: 0,
            },
        ];

        let threaded = thread_of(&armed, &world, &ws_root_of(&ws), &root);
        let PlanEdit::SetProperty { rev, .. } = &threaded[0].edit else {
            panic!("shape preserved");
        };
        assert_eq!(
            rev.as_deref(),
            Some(entry.rev.as_str()),
            "an unread target threads the ENTRY file rev — the read ritual is \
             dissolved; the §5.1 world guard is the enforcement point"
        );
        let PlanEdit::Append { rev, .. } = &threaded[1].edit else {
            panic!("shape preserved");
        };
        assert_eq!(
            rev.as_deref(),
            Some(alpha_rev.as_str()),
            "an append threads its section's ENTRY node rev, rev-free for the \
             author (put parity)"
        );
    }

    /// **The accident, made law — re-homed from the deleted CLI lane** (card
    /// `script-door-commit-premise-world-grain-vs-touch-set`, PR 2). The row it
    /// replaces was `mrd/src/script/cmd.rs`
    /// § `a_rows_rev_is_looked_up_by_its_own_path_not_by_read_order`, which
    /// pinned that `guarded()` looked a token up BY `arm.path` — so a program
    /// touching two files threads each row from the file THAT ROW targets.
    /// [`thread_entry`] keys the same way (`entry_toc(.., &arm.path)`), and
    /// nothing pinned it on this side: the surviving twin above arms two rows
    /// on ONE file, where a path-blind implementation passes.
    ///
    /// The fixture points ARM ORDER the other way on purpose — `other.md` is
    /// armed FIRST, `doc.md` second — so an implementation that took "the last
    /// file seen" would thread `doc.md`'s revs onto the row armed at
    /// `other.md`, and both assertions below would fail. Arm order is the whole
    /// discriminator here, as the fn name says: this row drives `thread_entry`
    /// over a constructed armed list and performs no read through the
    /// implementation, because threading never consults reads (review
    /// `dc6d9ca9` finding 4 — the CLI row this replaces was named
    /// `..._not_by_read_order`, and the prose lagged the rename).
    #[test]
    fn a_rows_entry_rev_is_looked_up_by_its_own_path_not_by_arm_order() {
        const OTHER: &str = "---\nstatus: parked\n---\n# Beta\n\nfour five\n";

        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        write(ws.join("other.md"), OTHER).unwrap();
        let (world, root) = pinned_world(&registry, &ws);
        let ws_root = ws_root_of(&ws);

        let other = entry_toc_of(&world, &ws_root, &root, "other.md").expect("other in world");
        let here = entry_toc_of(&world, &ws_root, &root, "doc.md").expect("doc in world");
        assert_ne!(
            other.rev, here.rev,
            "the fixture is only a test if the two files carry different revs"
        );

        let armed = vec![
            ArmedEdit {
                path: "other.md".to_owned(),
                edit: PlanEdit::SetProperty {
                    key: "status".to_owned(),
                    value: "done".to_owned(),
                    rev: None,
                },
                line: 2,
                depth: 0,
            },
            ArmedEdit {
                path: "doc.md".to_owned(),
                edit: PlanEdit::SetProperty {
                    key: "status".to_owned(),
                    value: "done".to_owned(),
                    rev: None,
                },
                line: 3,
                depth: 0,
            },
        ];

        let threaded = thread_of(&armed, &world, &ws_root, &root);
        let PlanEdit::SetProperty { rev, .. } = &threaded[0].edit else {
            panic!("shape preserved");
        };
        assert_eq!(
            rev.as_deref(),
            Some(other.rev.as_str()),
            "a row threads the entry rev of ITS OWN target, not of the file \
             armed after it"
        );
        let PlanEdit::SetProperty { rev, .. } = &threaded[1].edit else {
            panic!("shape preserved");
        };
        assert_eq!(
            rev.as_deref(),
            Some(here.rev.as_str()),
            "and the other target threads its own — the lookup is keyed, not \
             disabled"
        );
    }

    fn ws_root_of(ws: &Path) -> fs::WorkspaceRoot {
        fs::WorkspaceRoot(ws.to_path_buf())
    }

    /// A minimal request for driving [`commit`] directly.
    fn request_of(if_root: Option<wire::Root>) -> ScriptArgs {
        ScriptArgs {
            id: None,
            source: String::new(),
            args: std::collections::BTreeMap::new(),
            files: Vec::new(),
            actor: Some("agent:test".to_owned()),
            now: None,
            receipt: None,
            if_root,
            dry: false,
            expect_armed: None,
            effects: Vec::new(),
            invocation: None,
            token_count_endpoint: None,
            scope: None,
            guards: Vec::new(),
            peer_pid: None,
        }
    }

    /// One armed `set_property` on `doc.md`, threaded from the entry world —
    /// the smallest committable armed set.
    fn armed_on_doc(world: &Arc<WorkspaceEngine>, ws: &Path, root: &wire::Root) -> Vec<ArmedEdit> {
        let armed = vec![ArmedEdit {
            path: "doc.md".to_owned(),
            edit: PlanEdit::SetProperty {
                key: "status".to_owned(),
                value: "done".to_owned(),
                rev: None,
            },
            line: 1,
            depth: 0,
        }];
        thread_of(&armed, world, &ws_root_of(ws), root)
    }

    fn eval_of(armed: Vec<ArmedEdit>, recording: ScriptRecording) -> effects::ScriptEval {
        effects::ScriptEval {
            outcome: Ok(effects::ScriptFacts {
                bindings: std::collections::BTreeMap::new(),
            }),
            armed,
            recording,
            telemetry: effects::ScriptTelemetry {
                fuel_used: 0,
                mem_used: 0,
                reads_used: 0,
                wall_ms: 0,
            },
        }
    }

    /// §4.6 touch premises: reads, expansion members and armed targets each
    /// hold the ENTRY leaf token; an armed BIRTH path holds `absent`; and the
    /// entry-value spelling is byte-identical to the door's own live mint —
    /// the two instruments cannot drift.
    #[test]
    fn touch_premises_cover_reads_expansions_and_arms_at_entry_values() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);
        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        let face = host.toc("doc.md", &[]).expect("entry world serves");

        let mut recording = ScriptRecording::default();
        recording.reads.push(effects::ReadRecord {
            path: "doc.md".to_owned(),
            section: None,
            line: 1,
            position: effects::ReadPosition::Echo,
            face: effects::ReadFace::Toc(face),
        });
        recording.expansions.push(effects::ExpansionRecord {
            pattern: "*.md".to_owned(),
            matched: vec!["doc.md".to_owned()],
        });
        let armed = vec![
            ArmedEdit {
                path: "doc.md".to_owned(),
                edit: PlanEdit::SetProperty {
                    key: "status".to_owned(),
                    value: "done".to_owned(),
                    rev: None,
                },
                line: 1,
                depth: 0,
            },
            ArmedEdit {
                path: "new/born.md".to_owned(),
                edit: PlanEdit::Create {
                    parent_hpath: Vec::new(),
                    title: "Born".to_owned(),
                    body: String::new(),
                    rev: None,
                },
                line: 2,
                depth: 0,
            },
        ];
        let eval = eval_of(armed, recording);

        let premises =
            touch_premises(&eval, Entry::of(&world), &root.0).expect("leaves are metadata");
        assert_eq!(
            premises.len(),
            2,
            "doc.md deduplicated across the three sources"
        );
        let doc = &premises[0];
        assert_eq!(doc.scope.as_deref(), Some(Path::new("doc.md")));
        let wire_serve::guard::PremiseValue::Token(entry_token) = &doc.value else {
            panic!("an existing member holds its entry token");
        };
        // Cross-instrument: the entry-value spelling equals the door's own
        // live mint while nothing has moved.
        let live =
            wire_serve::write::scope_token(&ws_root_of(&ws), None, Some(Path::new("doc.md")))
                .expect("mint")
                .expect("token");
        assert_eq!(*entry_token, live, "entry spelling ≡ door spelling");
        assert_eq!(
            premises[1],
            wire_serve::guard::Premise {
                scope: Some(PathBuf::from("new/born.md")),
                value: wire_serve::guard::PremiseValue::Absent,
            },
            "an armed birth premises ABSENCE at entry (§5.6)"
        );
    }

    /// The §4.6 headline: a foreign DISJOINT birth between entry and commit
    /// no longer refuses the script commit — the touch set held.
    #[test]
    fn a_disjoint_foreign_birth_no_longer_refuses_the_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);
        let eval = eval_of(armed_on_doc(&world, &ws, &root), ScriptRecording::default());

        // The disjoint foreign birth: a path the attempt never touched.
        write(ws.join("mover.md"), "# Mover\n\ndisjoint.\n").unwrap();

        // Absorb the foreign write into the door's instrument by a full
        // observation — the daemon's event feed does this in production;
        // the currency card (bug-trusted-overlay-unvouched) owns that
        // wiring, so this test does not depend on it.
        registry
            .domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&ws_root_of(&ws))
            .unwrap();

        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(
            matches!(leg, CommitLeg::Response(_)),
            "the touch set held — a disjoint birth must not refuse: {leg:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            DOC.replace("open", "done"),
            "the armed edit landed"
        );
    }

    /// The counter-proof: a foreign edit INSIDE the touch set still refuses,
    /// and the refusal names the moved premise's scope (§5.7).
    #[test]
    fn a_foreign_edit_inside_the_touch_set_refuses_naming_the_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);
        let eval = eval_of(armed_on_doc(&world, &ws, &root), ScriptRecording::default());

        // The foreign edit lands on the ARMED file itself.
        write(ws.join("doc.md"), DOC.replace("open", "parked")).unwrap();

        // Absorb the foreign write into the door's instrument by a full
        // observation — the daemon's event feed does this in production;
        // the currency card (bug-trusted-overlay-unvouched) owns that
        // wiring, so this test does not depend on it.
        registry
            .domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&ws_root_of(&ws))
            .unwrap();

        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        let CommitLeg::Conflict(raw) = leg else {
            panic!("a moved touched node refuses as a conflict: {leg:?}");
        };
        let frame: Value = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(
            frame["code"], "fingerprint_mismatch",
            "v3 spelling: {frame}"
        );
        assert_eq!(
            frame["scope"], "doc.md",
            "the refusal names the moved premise's scope: {frame}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            DOC.replace("open", "parked"),
            "nothing landed — the foreign state stands"
        );
    }

    /// The whole attempt holds its entry generation: a write landing on the
    /// armed file after the entry pin meets the door as a moved premise. An
    /// attempt that took its premises from the generation live at commit
    /// would find nothing moved and land its edit on bytes it never read.
    #[test]
    fn a_write_after_the_entry_pin_refuses_the_whole_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);

        // The foreign edit lands on the armed file, after the pin.
        write(ws.join("doc.md"), DOC.replace("open", "parked")).unwrap();
        // Absorb it into the door's instrument by a full observation, as the
        // daemon's event feed does in production.
        registry
            .domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&ws_root_of(&ws))
            .unwrap();

        let mut request = request_of(None);
        request.source = "put(\"doc.md\", props={\"status\": \"done\"})\n".to_owned();
        let trace = serve_in(&registry, &ws, &request, &world);

        assert_eq!(trace.entry_fingerprint, root.0, "the attempt's own entry");
        assert_eq!(
            trace.outcome,
            effects::trace::ScriptOutcome::Conflict,
            "a premise that moved after the pin refuses the commit: {trace:?}"
        );
        let raw = trace
            .commit
            .as_ref()
            .expect("the door's refusal is carried");
        let frame: Value = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(frame["code"], "fingerprint_mismatch", "{frame}");
        assert_eq!(
            frame["scope"], "doc.md",
            "the refusal names the moved premise's scope: {frame}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            DOC.replace("open", "parked"),
            "nothing landed — the foreign state stands"
        );
    }

    /// The caller's own `if_fingerprint` stays a WIDENING premise at the
    /// commit: strictest wins, so a moved WORLD refuses even when the touch
    /// set held (§4.6 — the caller pinned the world and gets world grain).
    #[test]
    fn the_callers_own_token_stays_a_widening_premise_at_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);
        let eval = eval_of(armed_on_doc(&world, &ws, &root), ScriptRecording::default());

        // Disjoint birth: the touch set holds; the WORLD moved.
        write(ws.join("mover.md"), "# Mover\n\ndisjoint.\n").unwrap();

        // Absorb the foreign write into the door's instrument by a full
        // observation — the daemon's event feed does this in production;
        // the currency card (bug-trusted-overlay-unvouched) owns that
        // wiring, so this test does not depend on it.
        registry
            .domain_cache(&ws)
            .lock()
            .unwrap()
            .root(&ws_root_of(&ws))
            .unwrap();

        let leg = commit(
            &registry,
            &ws,
            &request_of(Some(root.clone())),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(
            matches!(leg, CommitLeg::Conflict(_)),
            "the caller pinned the world; the world moved; strictest wins: {leg:?}"
        );
    }

    #[test]
    fn guarded_script_commit_refuses_outside_edit_when_cookie_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        registry.register(&ws);
        let ws_root = ws_root_of(&ws);
        let ring = registry.ring(&ws);
        let (_primed, _) = ring.prime(&ws_root, &registry).unwrap();
        let (world, root) = pinned_world(&registry, &ws);
        let before_doc = std::fs::read_to_string(ws.join("doc.md")).unwrap();
        let eval = eval_of(armed_on_doc(&world, &ws, &root), ScriptRecording::default());

        // Block `.meridian/cookies` so `door_observation_vouched` misses under the flock.
        let blocker = ws.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        create_dir_all(blocker.parent().unwrap()).unwrap();
        write(&blocker, "").unwrap();

        let (announced, resume) = ring.pause_next_door_observation();
        let req = request_of(Some(root.clone()));
        let leg = std::thread::scope(|scope| {
            let h = scope.spawn(|| commit(&registry, &ws, &req, &eval, Entry::of(&world), &root.0));
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
            // Outside edit lands after unlocked `refresh` and before `settle`.
            write(ws.join("mover.md"), "# Mover\n\noutside edit.\n").unwrap();
            assert!(registry.note_dirty(&ws, &[PathBuf::from("mover.md")]));
            resume.send(()).unwrap();
            h.join().unwrap()
        });
        assert!(
            matches!(leg, CommitLeg::Conflict(_)),
            "guarded script commit must refuse outside edit when cookie misses: {leg:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            before_doc
        );
    }

    /// With no live feed nothing reports a file edited while the script ran:
    /// the caller's workspace guard is judged on the disk right before the
    /// write lock.
    #[test]
    fn guarded_script_commit_refuses_an_edit_no_event_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);
        let before = std::fs::read_to_string(ws.join("doc.md")).unwrap();
        let eval = eval_of(armed_on_doc(&world, &ws, &root), ScriptRecording::default());
        registry.fail_feed(&ws);
        let mover = ws.join("mover.md");
        crate::server::during_preparation(move || write(mover, "# Mover\n").unwrap());
        let leg = commit(
            &registry,
            &ws,
            &request_of(Some(root.clone())),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(matches!(leg, CommitLeg::Conflict(_)), "{leg:?}");
        assert_eq!(std::fs::read_to_string(ws.join("doc.md")).unwrap(), before);
    }

    /// The reachability answer for two clients on one workspace (dogfood
    /// be74ba9b D-04/R3 follow-up): the touch-set commit guard IS reachable —
    /// `.meridian/write.lock` serializes only the COMMITS, never the script's
    /// eval, which runs outside the flock against the pinned entry world. A
    /// second client's guarded door commit landing inside that window moves a
    /// touched node, and the script's commit then refuses
    /// `fingerprint_mismatch` naming the moved scope. The racing dogfood could
    /// not instrument the window (60 two-process runs, zero touch-set
    /// conflicts — the interleave point does not exist over one socket);
    /// module grain sequences it deterministically.
    ///
    /// Both legs are real engine machinery: client A is a real program (a
    /// recorded read plus an armed edit, `effects::eval_script` against the
    /// pinned world); client B is the resident wire door itself
    /// (`splice` with the registry's ring and vouched cache — the exact call
    /// `server.rs` makes for a wire splice), taking and releasing the flock.
    /// Never a bare disk write.
    #[test]
    fn two_clients_on_one_workspace_reach_the_touch_set_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());

        // Client A, entry half: pin the entry world and evaluate a real
        // program — the read is recorded, the put arms one edit; both put
        // `doc.md` in the touch set.
        let (world, root) = pinned_world(&registry, &ws);
        let ctx = ScriptCtx {
            id: "script".to_owned(),
            args: std::collections::BTreeMap::new(),
            files: Vec::new(),
            effects: Vec::new(),
        };
        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        let mut eval = effects::eval_script(
            "doc = read(\"doc.md\")\nput(\"doc.md\", props={\"status\": \"done\"})\n",
            &ctx,
            ScriptLimits::default(),
            &mut host,
        );
        assert!(eval.outcome.is_ok(), "{:?}", eval.outcome);
        assert!(
            eval.recording.reads.iter().any(|r| r.path == "doc.md"),
            "the read is recorded — it is what premises doc.md"
        );
        eval.armed = thread_of(&eval.armed, &world, &ws_root_of(&ws), &root);

        // Client B: a guarded splice through the SAME resident door the
        // daemon's wire lane takes. The world has not moved for B, so B's
        // own §5.1 guard holds; the door flocks, commits, updates the
        // vouched cache, releases.
        let ring = registry.ring(&ws);
        let cache = registry.domain_cache(&ws);
        let observe =
            || registry.door_observation(&ws, &cache, crate::registry::DOOR_COOKIE_TIMEOUT);
        let b_args = wire_serve::write::SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path("doc.md".to_owned()),
            origin: wire_serve::guard::Origin::Wire,
            actor: Some("agent:client-b".to_owned()),
            now: None,
            receipt: None,
            if_root: Some(root.clone()),
            dry: false,
            force: false,
            edits: Vec::new(),
            plan_edits: vec![PlanEdit::SetProperty {
                key: "status".to_owned(),
                value: "parked".to_owned(),
                rev: None,
            }],
            pin: None,
            fields: std::collections::BTreeMap::default(),
        };
        let out = wire_serve::write::splice(
            &ws_root_of(&ws),
            Some(&*ring),
            &b_args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect("client B's guarded commit lands — the world had not moved for B");
        assert!(out.committed.is_some(), "a real commit, not a rehearsal");

        // Client A, commit half: the flock is free again, so `workspace_busy`
        // cannot answer — only the touch set can, and it names the node B
        // moved.
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        let CommitLeg::Conflict(raw) = leg else {
            panic!("a touched node moved by a second client refuses: {leg:?}");
        };
        let frame: Value = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(
            frame["code"], "fingerprint_mismatch",
            "the touch-set guard, not lock contention: {frame}"
        );
        assert_eq!(
            frame["scope"], "doc.md",
            "the refusal names the moved premise's scope: {frame}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            DOC.replace("open", "parked"),
            "client B's state stands; client A landed nothing"
        );
    }

    /// Wall site 2: the read builtin refuses on a lapsed clock — typed, in
    /// the entry's own vocabulary, **before any serve**.
    ///
    /// The second half of that sentence is now ASSERTED, not merely claimed
    /// (review `dc6d9ca9` finding 1, PR 213): a budget exists to stop WORK, so
    /// a row that pins only the refusal stays green while the wall moves below
    /// the serve and every lapsed read spends a document build first.
    ///
    /// The observable is this host's own `overlay`. Each read is handed ONE
    /// armed row for its target, so a serve would reach `doc_for`, build the
    /// entry document, apply the overlay and cache it — `overlay: None` after
    /// the refusal is the direct successor of the deleted CLI row's
    /// `door.calls == 0` ("the refusal fires before the trip is spent").
    ///
    /// **Aperture.** This pins `EntryWorldHost`, the § A.7 read builtin, which
    /// is the host the deleted lane's reads became. The effects-mode `LiveHost`
    /// carries its own wall and its own `reads_seen` counter (the observable
    /// the review named); it is a different site and not this row's subject.
    #[test]
    fn the_wall_clock_binds_at_the_read_builtin() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let (world, root) = pinned_world(&registry, &ws);

        let armed = vec![ArmedEdit {
            path: "doc.md".to_owned(),
            edit: PlanEdit::SetProperty {
                key: "status".to_owned(),
                value: "done".to_owned(),
                rev: None,
            },
            line: 1,
            depth: 0,
        }];
        let lapsed = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("the clock is past its first millisecond");

        let mut host = host_of(&world, &root, &ws, lapsed);
        let fault = host
            .toc("doc.md", &armed)
            .expect_err("lapsed clock refuses the toc read");
        assert!(
            fault.reason.contains("wall clock elapsed"),
            "the refusal names the budget: {}",
            fault.reason
        );
        assert!(
            host.overlay.is_none(),
            "the wall fires BEFORE any serve: a served read would have built and \
             cached the overlay document for its one armed row"
        );

        // The other read builtin, same law, same observable — `cat` carries a
        // second ordering hazard (selector resolution) and gets its own row.
        let mut host = host_of(&world, &root, &ws, lapsed);
        let fault = host
            .cat("doc.md", &ReadSel::parse("Alpha"), &armed)
            .expect_err("lapsed clock refuses the cat read");
        assert!(
            fault.reason.contains("wall clock elapsed"),
            "the refusal names the budget: {}",
            fault.reason
        );
        assert!(
            host.overlay.is_none(),
            "the wall fires before `cat` serves anything either"
        );
    }

    /// The commit leg's panic wall (review B1): a panicked splice is the
    /// in-process analog of a lost answer — the leg is [`CommitLeg::Unknown`],
    /// and the assembled trace SPEAKS: `commit_unknown: true` beside a
    /// refusal-shaped fault whose class splits on `dry` (resync live — the
    /// splice was ISSUED, so never resend; retry under dry — a rehearsal
    /// writes nothing). Never a plain refusal claiming nothing was applied:
    /// that is the one fabrication the marker exists to prevent. The panic
    /// itself has no honest trigger through the public op (the splice is
    /// refusal-shaped on every input), so the gate pins the leg the
    /// `catch_unwind` in `commit` feeds and the trace it assembles to.
    #[test]
    fn a_panicked_splice_speaks_commit_unknown_never_a_plain_refusal() {
        let eval = effects::ScriptEval {
            outcome: Ok(effects::ScriptFacts {
                bindings: std::collections::BTreeMap::new(),
            }),
            armed: vec![ArmedEdit {
                path: "doc.md".to_owned(),
                edit: PlanEdit::SetProperty {
                    key: "status".to_owned(),
                    value: "done".to_owned(),
                    rev: None,
                },
                line: 2,
                depth: 0,
            }],
            recording: ScriptRecording {
                expansions: Vec::new(),
                actor: String::new(),
                reads: Vec::new(),
                files: Vec::new(),
            },
            telemetry: effects::ScriptTelemetry {
                fuel_used: 0,
                mem_used: 0,
                reads_used: 0,
                wall_ms: 0,
            },
        };

        let live = ScriptTrace::assemble("entry-fp", &eval, CommitLeg::Unknown(lost_commit(false)));
        assert!(live.commit_unknown, "the marker is the whole point");
        assert_eq!(live.outcome, effects::trace::ScriptOutcome::Refused);
        assert!(live.commit.is_none(), "no answer exists to embed");
        let json = serde_json::to_value(&live).expect("a trace serializes");
        assert_eq!(
            json["commit_unknown"],
            Value::Bool(true),
            "the marker crosses the wire, never elided as a default"
        );
        let fault = live.fault.expect("refusal-shaped fault");
        assert_eq!(
            fault.recovery,
            Some(Recovery::Resync),
            "issued ⇒ resync, never resend"
        );
        assert!(
            fault.reason.contains("UNKNOWN"),
            "the reason states the indeterminacy: {}",
            fault.reason
        );

        let dry = ScriptTrace::assemble("entry-fp", &eval, CommitLeg::Unknown(lost_commit(true)));
        assert!(dry.commit_unknown);
        assert_eq!(
            dry.fault.expect("refusal-shaped fault").recovery,
            Some(Recovery::Retry),
            "a rehearsal writes nothing, so re-running is safe"
        );
    }

    /// The §12.1 seam of the entry-world law: an out-of-domain path (here a
    /// dot-directory page the default ignore excludes) is ADDRESSABLE and
    /// LIVE — it serves from a single-file disk load on every read, so a
    /// foreign mid-program change to it IS visible, exactly as the entry
    /// fingerprint never covered its bytes. The wire lane serves what the
    /// CLI lane serves: `mrd mcp` behaves the same as the CLI.
    #[test]
    fn an_out_of_domain_path_serves_live_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        create_dir_all(ws.join(".obsidian")).unwrap();
        write(
            ws.join(".obsidian/hidden.md"),
            "---\nstatus: open\n---\n# Hidden\n",
        )
        .unwrap();
        let (world, root) = pinned_world(&registry, &ws);
        assert!(
            !world
                .eager_docs()
                .unwrap()
                .contains_key(".obsidian/hidden.md"),
            "premise: the dot-directory page is outside the hash domain"
        );

        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        let face = host
            .toc(".obsidian/hidden.md", &[])
            .expect("§12.1: addressable by explicit path");
        assert_eq!(face.fm.get("status").map(String::as_str), Some("open"));

        // The stand-still guarantee does not extend outside the domain: a
        // foreign edit BETWEEN reads is visible, because each read is a live
        // single-file load the pin never covered.
        write(
            ws.join(".obsidian/hidden.md"),
            "---\nstatus: parked\n---\n# Hidden\n",
        )
        .unwrap();
        let moved = host.toc(".obsidian/hidden.md", &[]).expect("still serves");
        assert_eq!(
            moved.fm.get("status").map(String::as_str),
            Some("parked"),
            "out-of-domain reads are LIVE — the pin never covered this file"
        );
    }

    #[test]
    fn a_wide_expansion_does_not_read_the_corpus_under_the_flock() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let names: Vec<String> = (0..200).map(|i| format!("m{i}.md")).collect();
        for n in &names {
            write(ws.join(n), "# M\n").unwrap();
        }
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);
        let mut rec = ScriptRecording::default();
        rec.expansions.push(effects::ExpansionRecord {
            pattern: "m*.md".into(),
            matched: names,
        });
        let eval = eval_of(armed_on_doc(&world, &ws, &root), rec);
        wire_serve::write::reset_premise_reads();
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(matches!(leg, CommitLeg::Response(_)), "{leg:?}");
        assert!(
            wire_serve::write::premise_reads() <= 1,
            "expected <= 1 premise read under flock, got {}",
            wire_serve::write::premise_reads()
        );
    }

    #[test]
    fn a_wide_expansion_refuses_an_unreported_matched_file_edit_with_failed_watcher() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let names: Vec<String> = (0..200).map(|i| format!("m{i}.md")).collect();
        for n in &names {
            write(ws.join(n), "# M\n").unwrap();
        }
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);
        let before_doc = std::fs::read_to_string(ws.join("doc.md")).unwrap();

        // Fail the watcher so no event reports the outside edit below.
        registry.fail_feed(&ws);
        write(ws.join("m42.md"), "# M\n\nedited by another writer.\n").unwrap();

        let mut rec = ScriptRecording::default();
        rec.expansions.push(effects::ExpansionRecord {
            pattern: "m*.md".into(),
            matched: names,
        });
        let eval = eval_of(armed_on_doc(&world, &ws, &root), rec);
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        let CommitLeg::Conflict(raw) = leg else {
            panic!("expected conflict when matched file m42.md changed on failed watcher: {leg:?}");
        };
        let frame: Value = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(frame["code"], "fingerprint_mismatch", "{frame}");
        assert_eq!(frame["scope"], "m42.md", "{frame}");
        assert_eq!(
            std::fs::read_to_string(ws.join("doc.md")).unwrap(),
            before_doc,
            "target must stay untouched on refused commit"
        );
    }

    #[test]
    fn a_wide_expansion_with_failed_watcher_does_not_reread_settled_corpus_under_flock() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        let names: Vec<String> = (0..200).map(|i| format!("m{i}.md")).collect();
        for n in &names {
            write(ws.join(n), "# M\n").unwrap();
        }
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);

        // Wait past the calibrated timestamp granule so the seeded files are
        // strictly settled relative to the pre-lock watermark.
        let granule = {
            let cache = registry.domain_cache(&ws);
            let memo = cache.lock().unwrap();
            match memo.calibration() {
                Some(fs::stable::Calibration::Measured { granule_ns }) => *granule_ns,
                _ => 20_000_000,
            }
        };
        std::thread::sleep(Duration::from_nanos(
            granule.saturating_mul(2).max(20_000_000),
        ));

        registry.fail_feed(&ws);
        let mut rec = ScriptRecording::default();
        rec.expansions.push(effects::ExpansionRecord {
            pattern: "m*.md".into(),
            matched: names,
        });
        let eval = eval_of(armed_on_doc(&world, &ws, &root), rec);
        wire_serve::write::reset_premise_reads();
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(matches!(leg, CommitLeg::Response(_)), "{leg:?}");
        assert!(
            wire_serve::write::premise_reads() <= 1,
            "failed-watcher fallback must not re-read settled corpus under flock, got {}",
            wire_serve::write::premise_reads()
        );
    }

    #[test]
    fn a_wide_expansion_set_commit_guards_edits_without_corpus_reads_under_flock() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        write(ws.join("doc2.md"), DOC).unwrap();
        let names: Vec<String> = (0..200).map(|i| format!("m{i}.md")).collect();
        for n in &names {
            write(ws.join(n), "# M\n").unwrap();
        }
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);
        let mut armed = armed_on_doc(&world, &ws, &root);
        let armed2 = vec![ArmedEdit {
            path: "doc2.md".to_owned(),
            edit: PlanEdit::Append {
                hpath: vec![wire::HpathSeg {
                    h: "Alpha".into(),
                    n: None,
                }],
                body: "\nsecond armed\n".to_owned(),
                rev: None,
            },
            line: 1,
            depth: 0,
        }];
        armed.extend(thread_of(&armed2, &world, &ws_root_of(&ws), &root));

        let mut rec = ScriptRecording::default();
        rec.expansions.push(effects::ExpansionRecord {
            pattern: "m*.md".into(),
            matched: names.clone(),
        });
        let eval = eval_of(armed.clone(), rec);
        wire_serve::write::reset_premise_reads();
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(matches!(leg, CommitLeg::Response(_)), "{leg:?}");
        assert!(
            wire_serve::write::premise_reads() <= 2,
            "set commit expected <= 2 premise reads under flock, got {}",
            wire_serve::write::premise_reads()
        );

        // Now verify a matched file edited with a failed watcher refuses a set commit.
        let (world2, root2) = pinned_world(&registry, &ws);
        let mut armed_next = armed_on_doc(&world2, &ws, &root2);
        armed_next.extend(thread_of(&armed2, &world2, &ws_root_of(&ws), &root2));
        registry.fail_feed(&ws);
        write(ws.join("m99.md"), "# M\n\nchanged on set commit.\n").unwrap();
        let mut rec2 = ScriptRecording::default();
        rec2.expansions.push(effects::ExpansionRecord {
            pattern: "m*.md".into(),
            matched: names,
        });
        let eval2 = eval_of(armed_next, rec2);
        let leg2 = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval2,
            Entry::of(&world2),
            &root2.0,
        );
        let CommitLeg::Conflict(raw) = leg2 else {
            panic!("expected set commit conflict on m99.md: {leg2:?}");
        };
        let frame: Value = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(frame["code"], "fingerprint_mismatch", "{frame}");
        assert_eq!(frame["scope"], "m99.md", "{frame}");
    }

    #[test]
    fn an_unhashed_page_moved_after_the_scripts_read_refuses() {
        for (source, label) in [
            (
                "doc = read(\".obsidian/hidden.md\")\nput(\".obsidian/hidden.md\", props={\"status\": \"done\"})\n",
                "set_property",
            ),
            (
                "doc = read(\".obsidian/hidden.md\")\nput(\".obsidian/hidden.md\", section=\"Hidden\", append=\"from script\")\n",
                "append",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let registry = registry_in(tmp.path());
            let ws = seeded_ws(tmp.path());
            create_dir_all(ws.join(".obsidian")).unwrap();
            let page = ws.join(".obsidian/hidden.md");
            write(&page, "---\nstatus: open\n---\n# Hidden\n\ninitial\n").unwrap();
            let (world, root) = pinned_world(&registry, &ws);
            let ctx = ScriptCtx {
                id: "script".into(),
                args: std::collections::BTreeMap::default(),
                files: Vec::new(),
                effects: Vec::new(),
            };
            let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
            let mut eval = effects::eval_script(source, &ctx, ScriptLimits::default(), &mut host);
            assert!(eval.outcome.is_ok(), "{label}: {:?}", eval.outcome);
            let unhashed_reads = host.unhashed_reads.into_inner();
            let theirs = "---\nstatus: parked\n---\n# Hidden\n\ntheirs\n";
            write(&page, theirs).unwrap(); // after the read, before threading
            eval.armed = thread_entry_with_unhashed(
                &eval.armed,
                Entry::of(&world),
                &ws_root_of(&ws),
                &root,
                &unhashed_reads,
            )
            .expect("threading from recorded unhashed read succeeds");
            let leg = commit(
                &registry,
                &ws,
                &request_of(None),
                &eval,
                Entry::of(&world),
                &root.0,
            );
            assert!(
                matches!(leg, CommitLeg::Refused(_)),
                "{label}: stale unhashed page must refuse commit: {leg:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&page).unwrap(),
                theirs,
                "{label}: their commit survives: {leg:?}"
            );
        }
    }

    #[test]
    fn a_threaded_rev_of_an_unhashed_page_is_the_rev_the_program_read() {
        // Covers all three out-of-domain classes (dot dir, slash-less rule
        // pruning a directory, and symlinked directory; warm-named-read-r4
        // reliability-reviewer.json + PR 583).
        #[derive(Clone, Copy)]
        enum Kind {
            Dot,
            Pruned,
            Symlink,
        }
        for (kind, rel) in [
            (Kind::Dot, ".notes/x.md"),
            (Kind::Pruned, "pruned/x.md"),
            (Kind::Symlink, "linkdir/x.md"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let registry = registry_in(tmp.path());
            let ws = seeded_ws(tmp.path());
            let page = match kind {
                Kind::Dot => {
                    create_dir_all(ws.join(".notes")).unwrap();
                    ws.join(".notes/x.md")
                }
                Kind::Pruned => {
                    create_dir_all(ws.join("meridian")).unwrap();
                    write(
                        ws.join("meridian/domain.md"),
                        "---\nversion: 1\nignore:\n  - pruned\n---\n# Domain\n",
                    )
                    .unwrap();
                    create_dir_all(ws.join("pruned")).unwrap();
                    ws.join("pruned/x.md")
                }
                Kind::Symlink => {
                    let target_dir = ws.join("real-dir");
                    create_dir_all(&target_dir).unwrap();
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&target_dir, ws.join("linkdir")).unwrap();
                    ws.join("linkdir/x.md")
                }
            };
            #[cfg(not(unix))]
            if matches!(kind, Kind::Symlink) {
                continue;
            }
            write(&page, "---\ncount: 1\n---\n# X\n").unwrap();
            let (world, root) = pinned_world(&registry, &ws);
            let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
            let read_rev = host.toc(rel, &[]).unwrap().rev;
            let unhashed_reads = host.unhashed_reads.into_inner();
            let theirs = "---\ncount: 5\n---\n# X\n";
            write(&page, theirs).unwrap();
            let armed = vec![ArmedEdit {
                path: rel.into(),
                line: 1,
                depth: 0,
                edit: PlanEdit::SetProperty {
                    key: "count".into(),
                    value: "2".into(),
                    rev: None,
                },
            }];
            let out = thread_entry_with_unhashed(
                &armed,
                Entry::of(&world),
                &fs::WorkspaceRoot(ws.clone()),
                &root,
                &unhashed_reads,
            )
            .unwrap();
            let PlanEdit::SetProperty { rev, .. } = &out[0].edit else {
                panic!("expected SetProperty");
            };
            assert_eq!(
                rev.as_deref(),
                Some(read_rev.as_str()),
                "{rel}: threaded rev must match the rev the program read"
            );
            let eval = eval_of(out, ScriptRecording::default());
            let leg = commit(
                &registry,
                &ws,
                &request_of(None),
                &eval,
                Entry::of(&world),
                &root.0,
            );
            assert!(
                matches!(leg, CommitLeg::Refused(_)),
                "{rel}: stale commit must refuse: {leg:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&page).unwrap(),
                theirs,
                "{rel}: count: 5 must survive"
            );
        }
    }

    #[test]
    fn a_concurrently_born_in_domain_file_is_never_overwritten_by_script_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);

        // `born.md` is in-domain and ABSENT at script entry.
        let armed = vec![ArmedEdit {
            path: "born.md".into(),
            line: 1,
            depth: 0,
            edit: PlanEdit::SetProperty {
                key: "status".into(),
                value: "script".into(),
                rev: None,
            },
        }];

        // Another writer concurrently creates `born.md` before threading/commit.
        let theirs = "---\nstatus: theirs\n---\n# Born\n";
        write(ws.join("born.md"), theirs).unwrap();

        let unhashed = std::collections::BTreeMap::new();
        let threaded = thread_entry_with_unhashed(
            &armed,
            Entry::of(&world),
            &ws_root_of(&ws),
            &root,
            &unhashed,
        )
        .expect("threading succeeds");
        let PlanEdit::SetProperty { rev, .. } = &threaded[0].edit else {
            panic!("expected SetProperty");
        };
        assert!(
            rev.is_none(),
            "must not thread rev from a concurrently born in-domain file: {rev:?}"
        );

        let eval = eval_of(threaded, ScriptRecording::default());
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(
            matches!(leg, CommitLeg::Conflict(_)),
            "concurrently born in-domain file must conflict on Absent premise: {leg:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("born.md")).unwrap(),
            theirs,
            "their newly born in-domain file must survive"
        );
    }

    /// PR #646 R3 P1 #1 regression: a symlink concurrently created at an absent
    /// in-domain path (`born.md -> real.md`) must keep its `PremiseValue::Absent`
    /// and never thread `real.md`'s rev or destroy the symlink on commit.
    #[cfg(unix)]
    #[test]
    fn a_concurrently_created_symlink_at_absent_in_domain_path_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        registry.register(&ws);
        let real = ws.join("real.md");
        let real_body = "---\nstatus: real\n---\n# Real\n";
        write(&real, real_body).unwrap();
        let (world, root) = pinned_world(&registry, &ws);

        // `born.md` is in-domain and absent at entry; concurrently create a
        // leaf symlink `born.md -> real.md`.
        let born = ws.join("born.md");
        std::os::unix::fs::symlink(&real, &born).unwrap();

        let armed = vec![ArmedEdit {
            path: "born.md".into(),
            line: 1,
            depth: 0,
            edit: PlanEdit::SetProperty {
                key: "status".into(),
                value: "script".into(),
                rev: None,
            },
        }];
        let unhashed = std::collections::BTreeMap::new();
        let threaded = thread_entry_with_unhashed(
            &armed,
            Entry::of(&world),
            &ws_root_of(&ws),
            &root,
            &unhashed,
        )
        .unwrap();
        let PlanEdit::SetProperty { rev, .. } = &threaded[0].edit else {
            panic!("expected SetProperty");
        };
        assert!(
            rev.is_none(),
            "concurrently created symlink at absent in-domain path must not thread target rev: {rev:?}"
        );
        let eval = eval_of(threaded, ScriptRecording::default());
        let premises =
            touch_premises_in(&eval, Entry::of(&world), &root.0, Some(ws.as_path())).unwrap();
        assert!(
            premises
                .iter()
                .any(|p| p.scope.as_deref() == Some(Path::new("born.md"))
                    && matches!(p.value, wire_serve::guard::PremiseValue::Absent)),
            "symlink at absent in-domain path must keep PremiseValue::Absent: {premises:?}"
        );
        let leg = commit(
            &registry,
            &ws,
            &request_of(None),
            &eval,
            Entry::of(&world),
            &root.0,
        );
        assert!(
            matches!(leg, CommitLeg::Conflict(_) | CommitLeg::Refused(_)),
            "script commit must not overwrite a concurrently created symlink: {leg:?}"
        );
        assert!(
            std::fs::symlink_metadata(&born)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink at born.md must survive untouched"
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), real_body);
    }

    /// PR #646 R3 P1 #2 regression: an in-domain file born concurrently after
    /// script entry must refuse `file_not_found` in `EntryWorldHost::with_entry_doc`
    /// and never enter `unhashed_reads`.
    #[test]
    fn a_concurrently_born_in_domain_file_refuses_file_not_found_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);

        // Birth `born.md` in-domain AFTER entry snapshot was pinned.
        write(ws.join("born.md"), "---\nstatus: foreign\n---\n# Born\n").unwrap();

        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        let err = host
            .toc("born.md", &[])
            .expect_err("concurrently born in-domain file must not serve live");
        assert!(
            err.reason.contains("file_not_found"),
            "expected file_not_found, got: {err:?}"
        );
        assert!(
            host.unhashed_reads.into_inner().is_empty(),
            "concurrently born in-domain file must never enter unhashed_reads"
        );
    }

    /// PR #646 R4 P1 #2 regression: `./doc.md` (`CurDir`), `./born.md`, and
    /// `sub/../born.md` must be rejected by `addr::confined` in `with_entry_doc`
    /// and never bypass domain membership or enter `unhashed_reads`.
    #[test]
    fn non_confined_paths_including_curdir_never_serve_live_or_enter_unhashed_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry_in(tmp.path());
        let ws = seeded_ws(tmp.path());
        create_dir_all(ws.join("sub")).unwrap();
        registry.register(&ws);
        let (world, root) = pinned_world(&registry, &ws);
        write(ws.join("born.md"), "---\nstatus: foreign\n---\n# Born\n").unwrap();

        let mut host = host_of(&world, &root, &ws, Instant::now() + Duration::from_secs(7));
        for bad in ["./doc.md", "./born.md", "sub/../born.md", "/etc/hosts"] {
            let err = host
                .toc(bad, &[])
                .expect_err("non-confined path must never serve live");
            assert!(
                err.reason.contains("file_not_found"),
                "{bad}: expected file_not_found, got {err:?}"
            );
        }
        assert!(
            host.unhashed_reads.into_inner().is_empty(),
            "non-confined paths must never enter unhashed_reads"
        );
    }
}

#[cfg(test)]
mod run_charging_tests {
    //! run-walk-real-roots (dogfood r2 D-USER F8): a live `run()`'s execution
    //! is metered on the run plane's own budget, never the script clock. The
    //! module-grain pin — the wire harness cannot place a deadline.

    use super::*;
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::time::{Duration, Instant};

    const TASKS: &str = "\
---
task.nap: \"[[#^b1]]\"
---

# Tasks

```bash
sleep 0.5
```
^b1
";

    /// The script clock admits a `run()` and then STOPS while the run plane
    /// executes: the run's own elapsed — its walks and its child — never
    /// costs the caller's wall clock. Before the fix, a run outliving the
    /// remaining clock made every later act fault (`wall clock elapsed
    /// before a live put`) even though the program's own compute was
    /// milliseconds.
    #[cfg(unix)]
    #[test]
    fn a_live_runs_execution_never_costs_the_script_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path().join("cache");
        create_dir_all(&cache_root).unwrap();
        let registry = Registry::new(
            StateStore::new(tmp.path().join("state.json")),
            cache_root,
            Vec::new(),
        );
        let ws = tmp.path().join("ws");
        create_dir_all(&ws).unwrap();
        write(ws.join("tasks.md"), TASKS).unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        registry.warm_or_build(&ws).expect("entry pass");
        let world = registry.engine_snapshot(&ws).expect("pinned world");
        let entry = world.at_fingerprint.0.clone();

        // A budget the 0.5s nap CANNOT fit inside: only stopping the clock
        // during the run's execution lets the next act through.
        let host = LiveHost {
            registry: &registry,
            ws: fs::WorkspaceRoot(ws.clone()),
            ws_path: ws.clone(),
            root: wire::Root(entry),
            deadline: std::cell::Cell::new(Instant::now() + Duration::from_millis(250)),
            actor: String::new(),
            now: None,
            invocation: "scr-t1".to_owned(),
            token_count_endpoint: None,
            peer_pid: None,
            run_seq: std::cell::Cell::new(0),
            reads_seen: std::cell::Cell::new(0),
            acts: std::cell::RefCell::new(Vec::new()),
        };
        let mut host = host;
        let row = host
            .run_live(
                "tasks.md",
                Some("nap"),
                Vec::new(),
                std::collections::BTreeMap::default(),
                false,
                1,
            )
            .expect("the run is admitted and answers a row");
        assert!(row.is_object(), "a § A.8 row came back: {row}");
        assert!(
            host.within_deadline("a live put").is_ok(),
            "the run plane's own elapsed must not cost the script clock — \
             the act AFTER a long run is still admitted"
        );
    }
}
