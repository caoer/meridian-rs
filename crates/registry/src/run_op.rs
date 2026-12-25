//! § A.8 `run` — page-task execution over the wire (run-crossing ruling,
//! 2026-08-13; `docs/wire-contract.md` § A.8, `docs/run-plane.md`).
//!
//! A LIST of targets on the bound workspace, run SEQUENTIALLY in list order
//! through the run plane's own seam ([`run::runner::run`]) — the serve path
//! consumes the plane, it never re-implements it (the charter amendment).
//! Each target answers for itself in a per-target row; no aggregate boolean
//! exists in the body. This op is also the transport of the ruled production
//! ARMING door ("use mrd run to run it"): arming gets no surface of its own —
//! a rule page's activation task is a task like any other, and the receipt is
//! the arming record.
//!
//! Laws held here, each pinned by `tests/run_op.rs`:
//!
//! - **Per-target independence**: a refused or failed target never halts,
//!   gates, or colors a later one; rows land in request order.
//! - **§9 identity**: the engine mints none — `invocation` is the host's
//!   base, per-target ids derive `<base>-t<index>`; a supplied `actor`
//!   threads into the receipt's actor fact.
//! - **Receipts are the plane's own**: engine-appended to
//!   [`run::executor::RECEIPT_FILE`] under the per-target anchor
//!   `r-<invocation>` — no receipt field exists on the wire.
//! - **U16 amendment**: the bash step's cwd on THIS op is the bound
//!   workspace root; the CLI entry is unchanged.
//! - **Refusal split**: the CLI triad's exit-2 family answers
//!   `class:"invocation"` rows, the exit-1 family `class:"run"` rows; §8
//!   `ok:false` frames answer only what never reached the plane.

use std::path::Path;
use std::time::Instant;

use effects::EvalLimits;
use run::address::AddressError;
use run::caps::{self, CapsError};
use run::executor::{RECEIPT_FILE, ReceiptAddr};
use run::fence::TaskLanguage;
use run::runner::{self, RunSpec, RunnerError};
use serde_json::{Map, Value, json};

use run::modes;
use wire::{ErrorBody, ErrorCode};

use crate::registry::Registry;
use wire_serve::rev::Rev;

/// Empty run-birth fields for callers with no frame passthrough in reach
/// (the script plane's in-script `run()` — its entry carries no `fields`
/// today, so a birth it commits lands unstamped, the documented bare-door
/// behavior).
pub(crate) static EMPTY_RUN_FIELDS: std::collections::BTreeMap<String, String> =
    std::collections::BTreeMap::new();

/// The wire arm hands the runner the same empty S1 ruleset as the CLI: the
/// cascade short-circuits vacuously before any apply.
const S1_RULES: &[effects::Rule] = &[];

/// Serve one `run` frame end to end, answering the full NDJSON line.
///
/// Routed from `handle_line` BEFORE the generic `serve_wire` path because the
/// success body embeds the run plane's own report objects verbatim — not a
/// `ResponseBody` variant.
#[cfg(test)]
pub(crate) fn serve_line(
    registry: &Registry,
    attached: Option<&Path>,
    obj: &Map<String, Value>,
    rev: Rev,
) -> String {
    serve_line_with_peer(registry, attached, obj, rev, None)
}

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
    // Strict decode first (rev-agnostic), then the v3 gate — the script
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
    let wire::Op::Run {
        targets,
        invocation,
        prelude,
        actor,
        now,
        fields,
        ambient,
    } = op
    else {
        // decode() maps the "run" tag to Op::Run only; any other arm here is
        // a routing defect, answered loud rather than misdispatched.
        return error_line(id, ErrorBody::new(ErrorCode::Internal), rev);
    };
    let request = RunArgs {
        targets,
        invocation,
        prelude,
        actor,
        now,
        fields,
        ambient,
    };
    // Some fires are notices nobody sends again: a fire runs whoever still
    // waits for it, and a stop ends it before it begins
    // (`docs/wire-contract.md` §8.1.1).
    let _finish = request
        .targets
        .iter()
        .any(|target| matches!(target.mode, Some(wire::RunMode::Fire)))
        .then(|| fs::caller::while_wanted(|| true));
    // A mode-bearing target reads the PINNED corpus, so the submission takes
    // the same § 3.2 cold gate the script op takes: on a cold workspace the
    // drawer rebuilds in the background and the attempt never begins
    // (`corpus_warming`, retry). A fire is not the read door, so § 3.2's
    // never-blocked promise does not cover it — it refuses, it does not wait,
    // and it does not bypass.
    if request.targets.iter().any(modes::is_mode_target) {
        let gate = timing::op::phase("run.gate");
        let gated = crate::server::cold_gate_wire(registry, ws);
        gate.stop();
        if let Err(error) = gated {
            return error_line(id, *error, rev);
        }
    }
    let rows = serve(registry, ws, &request);
    let elapsed = started.elapsed();
    crate::server::log_dropped(
        "run",
        Some(ws),
        peer_pid,
        elapsed,
        Some((rows.len(), request.targets.len())),
    );
    crate::server::log_slow_op_with_meta(
        "run",
        elapsed,
        Some(ws),
        &ledger,
        crate::server::SlowOpMeta {
            peer_pid,
            query_hash: None,
            actor: request.actor.as_deref().filter(|s| !s.is_empty()),
        },
    );
    let mut frame = json!({"id": id, "ok": true, "body": {"targets": rows}});
    let duration_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    wire_serve::rev::attach_meta(&mut frame, duration_us);
    let mut line = serde_json::to_string(&frame).expect("a run frame serializes");
    line.push('\n');
    line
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
struct RunArgs {
    targets: Vec<wire::RunTarget>,
    invocation: String,
    /// Load-phase source (cap `run.mode`), one per call, shared by every
    /// mode-bearing target. Inert on a task target — the shipped path never
    /// reads it, which is what keeps "byte-identical for existing callers"
    /// a fact rather than a hope.
    prelude: Option<String>,
    actor: Option<String>,
    now: Option<String>,
    /// § A.2.1 passthrough for run-plane births (cap `run.fields`) —
    /// verbatim onto every `md.create` birth's `ctx.fields`.
    fields: std::collections::BTreeMap<String, String>,
    /// The caller's ambient directory (cap `run.ambient`), workspace-
    /// relative — bare `md.create` paths birth under it (md-create-ambient-
    /// paths, shape (c)). Path-law-validated at the strict decode wall.
    ambient: Option<String>,
}

/// The attempt: per target in list order, drive the plane and mint one row.
/// Each target answers for itself — the loop never breaks on a refusal.
///
/// Never refuses: decode already answered the frame-shape family, and plane
/// refusals ride the rows themselves (§ A.8).
///
/// Fewer rows than targets come back only when nobody waits for them any more
/// (`docs/wire-contract.md` §8.1.1): no target starts then, and one that ended
/// unfinished has no row.
fn serve(registry: &Registry, ws: &Path, request: &RunArgs) -> Vec<Value> {
    let root = fs::WorkspaceRoot(ws.to_path_buf());
    // Delta honesty (§ A.8): every committed batch of every target mints its
    // frame on the bound workspace's ring, inside the executor's flock. The
    // same sink implements `BirthDoor`, routing `md.create` births through
    // `DoorPlane` + `ResidentDoor` lazily when a target actually emits one.
    let sink = timed("run.sink", || {
        crate::delta_sink::RingSink::new(registry, ws)
    });
    // The borrow has no budget, so it ends early for one reason.
    let Ok(cache) = live_task_memo(registry, ws, request) else {
        return Vec::new();
    };
    let host = RunHost {
        sink: &sink,
        fields: &request.fields,
        ambient: request.ambient.as_deref(),
        cache: cache.as_deref(),
    };
    let pinned = timed("run.world", || pinned_world(registry, ws, request));
    let any_mode = request.targets.iter().any(modes::is_mode_target);
    // The § 2.2 module cache, resident per workspace: a block is evaluated
    // once per rev, so a warm fire is one function call. The CLI has no
    // equivalent and passes `None` — a fresh process per invocation has
    // nowhere to keep one.
    let modules = any_mode.then(|| timed("run.modules", || registry.modules(ws)));
    let mut rows = Vec::with_capacity(request.targets.len());
    let mut unfinished = false;
    for (index, target) in request.targets.iter().enumerate() {
        unfinished = fs::caller::dropped().is_some();
        if unfinished || fs::caller::next_part().is_err() {
            break;
        }
        let invocation = format!("{}-t{index}", request.invocation);
        let row = timing::op::phase("run.row");
        if modes::is_mode_target(target) {
            rows.push(match (&pinned, target.source.as_deref()) {
                // A `source` target carries the page's bytes instead of its
                // name, and the wall RELAXES `page` for it. So there is no
                // page to find, and the lookup below would look up the empty
                // string, miss, and answer `bad_path` naming nothing — which
                // is what every `hooks check --file <draft>` got: the draft
                // path lived in `modes::mode_row` and no wire caller reached
                // it. Dispatched here, to the same owner the CLI reaches.
                (Some(world), Some(source)) => modes::draft_row(
                    &modes::DraftWorld {
                        root: &root,
                        declaring_root: Some(ws),
                        observed_root: &world.at_fingerprint,
                        prelude: request.prelude.as_deref(),
                    },
                    target,
                    source,
                    &invocation,
                ),
                (Some(world), None) => entry_row(
                    &**world,
                    registry.residency_controller(),
                    modules.as_deref(),
                    &target.page,
                    &invocation,
                    |page| {
                        modes::mode_row(
                            &modes::ModeWorld {
                                page,
                                root: &root,
                                declaring_root: Some(ws),
                                observed_root: &world.at_fingerprint,
                                prelude: request.prelude.as_deref(),
                                doors: modes::Doors {
                                    delta: Some(host.sink),
                                    birth_door: Some(host.sink),
                                    fields: Some(host.fields),
                                    ambient: host.ambient,
                                },
                                cache: modules.as_deref().map(|m| m as &dyn modes::ModuleCache),
                            },
                            target,
                            &invocation,
                            request.actor.as_deref(),
                            request.now.as_deref(),
                        )
                    },
                ),
                // The reaper won the warm→pin race — the same transient the
                // read path names, answered on the row so its siblings still
                // report for themselves.
                (None, _) => json!({
                    "page": target.page,
                    "invocation": invocation,
                    "result": "refused",
                    "fault": {
                        "class": "corpus_race",
                        "reason": "the warm engine was reaped between the entry pass and \
                                   the pin — transient; retry",
                    },
                }),
            });
            row.stop();
            continue;
        }
        rows.push(row_for_target(
            &root,
            ws,
            target,
            &invocation,
            request.actor.as_deref(),
            request.now.as_deref(),
            &host,
        ));
        row.stop();
    }
    let last_dropped = rows.len() == request.targets.len() && fs::caller::dropped().is_some();
    if unfinished || last_dropped {
        rows.pop();
    }
    // The pins go here, in the ledger: the last pin on a generation a rebuild
    // replaced frees that whole corpus on this thread.
    timed("run.release", move || drop((modules, pinned, cache, sink)));
    rows
}

/// Observation unification (engine-warm-cost design § 5): a LIVE task target's
/// bash bracket observes through the workspace's resident domain memo — the
/// same instrument every currency pass runs on. Borrowed for that target class
/// alone (`RunHost::cache`): a mode row never observes through it, and the
/// borrow waits behind any currency pass for as long as the run's caller does.
///
/// # Errors
/// The error of [`fs::caller::check`].
fn live_task_memo(
    registry: &Registry,
    ws: &Path,
    request: &RunArgs,
) -> std::io::Result<Option<std::sync::Arc<std::sync::Mutex<fs::DomainCache>>>> {
    request
        .targets
        .iter()
        .any(|t| !modes::is_mode_target(t) && !t.dry.unwrap_or(false))
        .then(|| timed("run.memo", || registry.domain_cache_for_caller(ws)))
        .transpose()
}

/// `f`, charged to the slow-op ledger as `name`.
fn timed<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    let phase = timing::op::phase(name);
    let value = f();
    phase.stop();
    value
}

/// One mode row over its page: what the row reads of it ([`modes::Page`]) is
/// copied out of the pinned generation under an interactive lease that ends
/// before the row runs (merkle-spec §6.8). A block's Starlark and `bash()`
/// execute with no body of the generation pinned, and the row keeps no parse
/// tree of the page. Under a residency host, `charge` is its controller and
/// every live copy carries a measured floor charge until its allocation is
/// destroyed — until the row ends when uncached, or until the last reference
/// drops on replacement, cache clear, or workspace eviction when cached in
/// `modules` (merkle-spec §6.4). Every arm answers on the row, so its siblings
/// still report for themselves.
fn entry_row(
    world: &dyn model::catalog::DocumentCatalog,
    charge: Option<&crate::residency::controller::Controller>,
    modules: Option<&crate::run_modules::WorkspaceModules>,
    page: &str,
    invocation: &str,
    row: impl FnOnce(&modes::Page) -> Value,
) -> Value {
    let refused = |class: &str, reason: String| {
        json!({
            "page": page,
            "invocation": invocation,
            "result": "refused",
            "fault": {"class": class, "reason": reason},
        })
    };
    if let (Some(modules), Some(rev)) = (modules, world.revision(page))
        && let Some(cached) = modules.get_page(page, &rev.0)
    {
        // A cached copy already carries its own floor charge for its full
        // lifetime; take a per-row charge only if the cache entry was
        // populated without a controller.
        let fallback_charge =
            (!cached.is_charged())
                .then_some(charge)
                .flatten()
                .and_then(|controller| {
                    controller
                        .charge_floor(cached.page().heap_bytes())
                        .inspect_err(|error| {
                            timing::say!("run: a page copy was not charged: {error}");
                        })
                        .ok()
                });
        let answer = row(cached.page());
        drop(cached);
        drop(fallback_charge);
        return answer;
    }
    match model::catalog::read(world, page, modes::Page::of) {
        Ok(Some(copied)) => {
            // Under a residency host every live page copy carries a measured
            // floor charge until its allocation is destroyed (merkle-spec
            // §6.4). Pairing `Page` and `Floor` inside `Arc<CachedPage>` (with
            // `Page` dropped before `Floor`) holds the charge for the row's
            // life when uncached, and across cache hits and in-flight rows
            // until the last reference drops when cached in `modules`.
            let charged = charge.and_then(|controller| {
                controller
                    .charge_floor(copied.heap_bytes())
                    .inspect_err(|error| timing::say!("run: a page copy was not charged: {error}"))
                    .ok()
            });
            let cached = std::sync::Arc::new(crate::run_modules::CachedPage::new(copied, charged));
            let cached = match modules {
                Some(modules) if charge.is_none() || cached.is_charged() => {
                    modules.put_page(page.to_owned(), cached)
                }
                _ => cached,
            };
            let answer = row(cached.page());
            drop(cached);
            answer
        }
        // The pinned corpus does not carry this page.
        Ok(None) => refused(
            "bad_path",
            format!("no such page in the pinned corpus: {page}"),
        ),
        // The pinned corpus carries it and cannot lend it. Never the
        // workspace file in its place: that may be a newer page than the one
        // this submission pinned.
        Err(fault) if fault.is_transient() => {
            refused("workspace_busy", format!("{fault} — transient; retry"))
        }
        Err(fault) => refused("io_error", fault.to_string()),
    }
}

/// The world a mode-bearing submission runs against: the RESIDENT snapshot —
/// an `Arc` clone, the script op's entry (`script_op.rs`) — never the
/// `domain_snapshot` fold the task path takes. Pinned once per submission, so
/// every row of one call reads one corpus; `None` when no target bears a
/// mode, or the reaper won the warm→pin race (the row names that).
///
/// What the entry pays FIRST is per mode (run-plane § The world a mode-bearing
/// row runs against). A `load` is the resolver's question — what does this
/// page declare NOW — so it freshens the resident engine: the currency pass,
/// and the incremental fold when the fingerprint moved (a door write leaves
/// the resident engine untouched, so a resolver re-loading on the write's own
/// delta frame would otherwise read the pre-write page). A `fire` runs the
/// block the resolver already resolved against the resident corpus AS IT IS —
/// no currency pass — and its row's `rev` names the bytes that ran; the
/// prewarm sweep and every read keep the resident current. The pass holds the
/// memo across the extent-refresh floor, O(domain) in stats, so a fire that
/// drove it either ran that floor itself or parked unbounded behind the seat
/// that was, past the host's per-op deadline: a 70 ms fire at rest, 10 s host
/// timeouts under a concurrent sweep on a 59k-member root.
fn pinned_world(
    registry: &Registry,
    ws: &Path,
    request: &RunArgs,
) -> Option<std::sync::Arc<crate::engine::WorkspaceEngine>> {
    if !request.targets.iter().any(modes::is_mode_target) {
        return None;
    }
    if request
        .targets
        .iter()
        .any(|t| matches!(t.mode, Some(wire::RunMode::Load)))
    {
        // Deliberately discarded: `cold_gate_wire` has already refused the
        // cold case with `corpus_warming`, so reaching here means a warm (or
        // warming) workspace and this call is the freshen, not the gate. A
        // bare `.ok()` otherwise reads as a swallowed failure. (PR 195
        // review, e9f1ae35, N1.)
        registry.warm_or_build(ws).ok();
    }
    registry.engine_snapshot(ws)
}

/// The daemon-side facilities one submission's targets ride: the workspace
/// ring's frame mint (§ A.8 Delta honesty) and the resident domain memo (the
/// observation instrument, card run-observation-unification). Both doors —
/// the § A.8 op arm and the § A.7 in-script `run()` — hold one per
/// submission, so the two instruments cannot drift apart between doors.
pub(crate) struct RunHost<'a> {
    /// Both `DeltaSink` (for declaring-page splices) and `BirthDoor` (for
    /// `md.create` births through `DoorPlane` + `ResidentDoor`).
    pub(crate) sink: &'a crate::delta_sink::RingSink<'a>,
    /// § A.2.1 run-frame `fields` (cap `run.fields`) — verbatim onto every
    /// `md.create` birth's `ctx.fields` this request commits.
    pub(crate) fields: &'a std::collections::BTreeMap<String, String>,
    /// The run frame's `ambient` (cap `run.ambient`) — the caller's ambient
    /// directory every bare birth target this request commits resolves
    /// under. `None` when the host attached none.
    pub(crate) ambient: Option<&'a str>,
    /// The resident domain memo — the bash bracket's observation instrument,
    /// borrowed for a LIVE task target alone. `None` on a submission with no
    /// such target (mode-only, or dry-only): borrowing it applies the feed's
    /// pending set under the memo lock and parks, unbounded, behind any
    /// currency pass holding it across the extent-refresh floor — a wait a
    /// row that never observes through it must not pay (run-plane § The
    /// world a mode-bearing row runs against).
    pub(crate) cache: Option<&'a std::sync::Mutex<fs::DomainCache>>,
}

/// One target → one row, whichever door invoked it — the § A.8 op arm's loop
/// body and the effects-mode `run()` builtin (§ A.7) share this seam, so the
/// two doors cannot drift. `sink` is the workspace ring's frame mint: both
/// doors are daemon-side, so both mint (Delta honesty); a dry target commits
/// nothing and therefore mints nothing.
pub(crate) fn row_for_target(
    root: &fs::WorkspaceRoot,
    ws: &Path,
    target: &wire::RunTarget,
    invocation: &str,
    actor: Option<&str>,
    now: Option<&str>,
    host: &RunHost<'_>,
) -> Value {
    // §2.1 echo law at the wire boundary: the receipt fact, the row's `page`
    // addressing, and the refusal rows all echo the target ref, so it
    // resolves to its ONE workspace-relative spelling here, before either
    // leg. A ref resolving outside the root has no such spelling and stays
    // verbatim — refusing it is the path-law door family's business.
    let resolved;
    let target = match fs::workspace_relative(root, &target.page) {
        Some(page) => {
            resolved = wire::RunTarget {
                page,
                ..target.clone()
            };
            &resolved
        }
        None => target,
    };
    if target.dry.unwrap_or(false) {
        dry_row(root, ws, target, invocation, actor, now, host)
    } else {
        execute_row(root, ws, target, invocation, actor, now, host)
    }
}

/// Execute one target through the plane's own seam and mint its row: the
/// report object verbatim plus addressing, or a refusal row.
fn execute_row(
    root: &fs::WorkspaceRoot,
    ws: &Path,
    target: &wire::RunTarget,
    invocation: &str,
    actor: Option<&str>,
    now: Option<&str>,
    host: &RunHost<'_>,
) -> Value {
    let timeout = match run::exec::configured_timeout(Some(ws)) {
        Ok(t) => t,
        Err(e) => return refusal_row(target, invocation, "invocation", &e.to_string(), None),
    };
    // Unreachable by construction — `serve` borrows the memo whenever a live
    // task target is present — answered on the row rather than misdispatched,
    // like every other routing defect on this op.
    let Some(cache) = host.cache else {
        return refusal_row(
            target,
            invocation,
            "run",
            "no observation memo was borrowed for this submission — a live task target \
             observes through the resident domain memo",
            None,
        );
    };
    let scratch = root.0.join(".meridian/scratch").join(invocation);
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        return refusal_row(
            target,
            invocation,
            "run",
            &format!("scratch dir: {e}"),
            None,
        );
    }
    let spec = RunSpec {
        page: &target.page,
        task: target.task.as_deref(),
        args: target.args.clone(),
        env: target.env.clone(),
        invocation_id: invocation,
        now,
        receipt: Some(ReceiptAddr {
            path: RECEIPT_FILE.to_owned(),
            anchor: format!("r-{invocation}"),
        }),
        pre_receipt: Some(ReceiptAddr {
            path: RECEIPT_FILE.to_owned(),
            anchor: format!("p-{invocation}"),
        }),
        scratch: &scratch,
        timeout,
        declaring_root: Some(ws),
        limits: EvalLimits::default(),
        actor,
        // § A.8's U16 amendment: a daemon has no meaningful cwd — the step
        // runs at the bound workspace root.
        step_cwd: Some(ws),
        delta: Some(host.sink),
        fields: host.fields,
        birth_door: Some(host.sink),
        ambient: host.ambient,
        // The daemon lane (card run-observation-unification): bracket
        // observations from the resident domain memo; the drawer memo stays
        // the CLI's instrument.
        observations: run::dispatch_bash::ObservationSource::Resident(cache),
    };
    // No live stream on the wire: the report's own sealed stdout record is
    // the exec-facts surface (§ A.8 — "this op streams nothing").
    let mut live = std::io::sink();
    let result = runner::run(root, &spec, S1_RULES, &mut live);
    let _ = std::fs::remove_dir_all(&scratch);
    match result {
        Ok(report) => {
            let mut row = serde_json::to_value(run::report::render(&report))
                .expect("a run report serializes");
            let obj = row.as_object_mut().expect("a report is an object");
            obj.insert("page".to_owned(), json!(target.page));
            obj.insert("invocation".to_owned(), json!(invocation));
            // Live grammar (the walk-wire boundary): the
            // pointer names the anchor as the file carries it (`^r-…`) and
            // joins with `§`, never the retired `#` — the spelling every
            // face teaching speaks. The path stays workspace-root-relative.
            obj.insert(
                "receipt".to_owned(),
                json!(format!("{RECEIPT_FILE} §^r-{invocation}")),
            );
            obj.insert("dry".to_owned(), json!(false));
            row
        }
        Err(e) => runner_refusal_row(root, target, invocation, &e),
    }
}

/// The plane's dry leg, row tense: the rehearsal seam ([`runner::rehearse`])
/// runs EVERY gate the live run enforces — address → contract → caps → eval →
/// the executor's own choke-point admission — and applies nothing. Refusals
/// arrive as the live run's own [`RunnerError`] values and ride the SAME
/// mapping ([`runner_refusal_row`]), so a rehearsed refusal is byte-identical
/// to the live one (dogfood r2 F2: dry-green must predict live-green).
fn dry_row(
    root: &fs::WorkspaceRoot,
    ws: &Path,
    target: &wire::RunTarget,
    invocation: &str,
    actor: Option<&str>,
    now: Option<&str>,
    host: &RunHost<'_>,
) -> Value {
    let spec = runner::RehearseSpec {
        page: &target.page,
        task: target.task.as_deref(),
        args: target.args.clone(),
        env: target.env.clone(),
        invocation_id: invocation,
        now,
        declaring_root: Some(ws),
        limits: EvalLimits::default(),
        actor,
        // Dry/live parity: the rehearsal resolves birth targets under the
        // SAME ambient the live leg would, so a dry effect list shows the
        // resolved landing paths (dogfood r2 F2).
        ambient: host.ambient,
    };
    match runner::rehearse(root, &spec) {
        Ok(rehearsal) => match rehearsal.outcome {
            runner::Rehearsed::Starlark { effects } => json!({
                "page": target.page,
                "invocation": invocation,
                "task": rehearsal.task,
                "lang": "starlark",
                "guarantee": "hermetic",
                "dry": true,
                "applied": false,
                "effects": effects,
            }),
            runner::Rehearsed::Bash { source } => json!({
                "page": target.page,
                "invocation": invocation,
                "task": rehearsal.task,
                "lang": "bash",
                "guarantee": TaskLanguage::Bash.guarantee_class().as_str(),
                "dry": true,
                "executed": false,
                "effects": caps::UNDECLARED_EFFECTS,
                "source": source,
            }),
        },
        Err(e) => runner_refusal_row(root, target, invocation, &e),
    }
}

/// Map a runner refusal onto the row classes — the CLI triad's split, row
/// tense: pre-eval faults (addressing, contract, authoring) are
/// `class:"invocation"`; everything past the gate is `class:"run"`.
fn runner_refusal_row(
    root: &fs::WorkspaceRoot,
    target: &wire::RunTarget,
    invocation: &str,
    error: &RunnerError,
) -> Value {
    match error {
        RunnerError::Address(e) => address_refusal_row(target, invocation, e),
        RunnerError::Contract(e) => {
            refusal_row(target, invocation, "invocation", &e.to_string(), None)
        }
        RunnerError::Violation(e) => {
            refusal_row(target, invocation, "invocation", &e.to_string(), None)
        }
        RunnerError::Caps(e) => caps_refusal_row(target, invocation, e),
        other => {
            // The several-tasks listing never lands here; every other address
            // fault did above. `root` keeps the signature honest for future
            // row enrichment without a second mapping seam.
            let _ = root;
            refusal_row(target, invocation, "run", &other.to_string(), None)
        }
    }
}

/// Address faults are the exit-2 family; the several-tasks fault carries the
/// declared names on its row (the CLI's list-then-exit-2, row tense).
fn address_refusal_row(target: &wire::RunTarget, invocation: &str, error: &AddressError) -> Value {
    let declared = match error {
        AddressError::ManyTasks { available } => Some(available.clone()),
        _ => None,
    };
    refusal_row(
        target,
        invocation,
        "invocation",
        &error.to_string(),
        declared,
    )
}

/// Cap faults split by leg exactly as at the CLI: a bash fence under a
/// read-only convention is the plane refusing (`run`); malformed
/// declarations are authoring faults (`invocation`).
fn caps_refusal_row(target: &wire::RunTarget, invocation: &str, error: &CapsError) -> Value {
    let class = match error {
        CapsError::BashFenceRefused { .. } => "run",
        CapsError::BadCap { .. }
        | CapsError::BadGlob { .. }
        | CapsError::RetiredTarget { .. }
        | CapsError::BadPattern { .. }
        | CapsError::Declaration { .. }
        | CapsError::TableEntry { .. } => "invocation",
    };
    refusal_row(target, invocation, class, &error.to_string(), None)
}

/// One refusal row: addressing plus the typed cause, verbatim.
fn refusal_row(
    target: &wire::RunTarget,
    invocation: &str,
    class: &str,
    reason: &str,
    declared_tasks: Option<Vec<String>>,
) -> Value {
    let mut refusal = json!({"class": class, "reason": reason});
    if let Some(declared) = declared_tasks {
        refusal["declared_tasks"] = json!(declared);
    }
    let mut row = json!({
        "page": target.page,
        "invocation": invocation,
        "refusal": refusal,
    });
    if let Some(task) = &target.task {
        row["task"] = json!(task);
    }
    row
}

#[cfg(test)]
mod tests {
    //! The entry's price per mode (run-plane § The world a mode-bearing row
    //! runs against): a fire borrows no memo and drives no currency pass; a
    //! load freshens the resident engine.

    use super::*;
    use crate::registry::Registry;
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::path::PathBuf;
    use std::sync::{Arc, PoisonError};
    use std::time::Duration;

    const HOOKS: &str = "\
# Hooks

```starlark
def run(event):
    return {\"deny\": \"no stash\", \"saw\": event[\"name\"]}

declare(on = \"PreToolUse\", match = \"Bash\")
```
^no-stash
";

    /// The same block, edited — a different length, so the member's stat
    /// key moves with its bytes.
    const HOOKS_EDITED: &str = "\
# Hooks

```starlark
def run(event):
    return {\"deny\": \"no stash, no push\", \"saw\": event[\"name\"]}

declare(on = \"PreToolUse\", match = \"Bash\")
```
^no-stash
";

    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    fn write_ws(home: &Path, files: &[(&str, &str)]) -> PathBuf {
        let ws = home.join("ws");
        create_dir_all(&ws).unwrap();
        for (rel, content) in files {
            let path = ws.join(rel);
            if let Some(parent) = path.parent() {
                create_dir_all(parent).unwrap();
            }
            write(path, content).unwrap();
        }
        ws
    }

    /// One v3 run frame, renamed exactly as `handle_line` renames it before
    /// routing here.
    fn frame(id: u64, targets: &Value) -> Map<String, Value> {
        let mut obj = json!({
            "id": id, "op": "run", "invocation": format!("t.{id}"), "targets": targets,
        })
        .as_object()
        .cloned()
        .expect("a frame is an object");
        wire_serve::rev::rename_request(&mut obj);
        obj
    }

    fn fire_frame(id: u64) -> Map<String, Value> {
        frame(
            id,
            &json!([{
                "page": "HOOKS.md", "block": "no-stash", "mode": "fire",
                "input": {"name": "PreToolUse", "id": "s:PreToolUse:t0"},
            }]),
        )
    }

    fn load_frame(id: u64) -> Map<String, Value> {
        frame(id, &json!([{"page": "HOOKS.md", "mode": "load"}]))
    }

    fn rows(line: &str) -> Vec<Value> {
        let resp: Value = serde_json::from_str(line.trim()).expect("one JSON line");
        assert_eq!(resp["ok"], json!(true), "the run op answers rows: {resp}");
        resp["body"]["targets"].as_array().cloned().unwrap()
    }

    /// A mode row's page is lent out of the pinned generation under an
    /// interactive lease, for that row.
    #[test]
    fn a_mode_row_reads_its_page_under_the_entry_lease() {
        use crate::entry_fixture::{Entry, docs};
        let docs = docs(&[("HOOKS.md", HOOKS)]);
        let world = Entry::new(&docs);
        let row = entry_row(
            &world,
            None,
            None,
            "HOOKS.md",
            "inv-t0",
            |page| json!({"pinned_page": *page == modes::Page::of(&docs["HOOKS.md"])}),
        );
        assert_eq!(row, json!({"pinned_page": true}));
        assert_eq!(
            (world.reads(), world.scans()),
            (1, 0),
            "the row serves this one page: an interactive lease, not a scan pin"
        );
        let absent = entry_row(&world, None, None, "gone.md", "inv-t1", |_| json!("ran"));
        assert_eq!(absent["fault"]["class"], "bad_path", "{absent:#}");
    }

    /// A cached page copy obeys the residency floor-charge law (merkle-spec
    /// §6.4): its floor charge stays held for as long as the copy lives in
    /// `WorkspaceModules` or in an in-flight row, cache hits reuse that charge
    /// without re-pinning or double-counting, an edit replaces the superseded
    /// revision and releases its charge once any in-flight row ends, and
    /// dropping `WorkspaceModules` releases every cached page's charge.
    #[test]
    fn a_warm_mode_row_caches_its_page_under_a_floor_charge_for_its_full_lifetime() {
        use crate::entry_fixture::{Entry, docs};
        use crate::residency::controller::Controller;
        use crate::run_modules::WorkspaceModules;

        let d1 = docs(&[("HOOKS.md", HOOKS)]);
        let w1 = Entry::new(&d1);
        let modules = WorkspaceModules::default();
        let controller = Controller::new(0);
        let _other = controller.charge_floor(1).unwrap();
        let base_floor = controller.report().floor;
        let copy1 = modes::Page::of(&d1["HOOKS.md"]).heap_bytes();
        let fire = |w: &Entry<'_>, inv: &str| {
            entry_row(
                w,
                Some(&controller),
                Some(&modules),
                "HOOKS.md",
                inv,
                |p| json!({"rev": p.file_rev(), "floor": controller.report().floor}),
            )
        };

        let first = fire(&w1, "inv-t0");
        assert_eq!(w1.reads(), 1, "first fire pins and copies once");
        assert_eq!(first["floor"], json!(base_floor + copy1));
        assert_eq!(
            controller.report().floor,
            base_floor + copy1,
            "cached page copy stays charged in floor after row ends"
        );

        let second = fire(&w1, "inv-t1");
        assert_eq!(
            w1.reads(),
            1,
            "second fire at the same file_rev hits the page cache without re-pinning"
        );
        assert_eq!(second["rev"], first["rev"]);
        assert_eq!(
            second["floor"],
            json!(base_floor + copy1),
            "cache hit reuses the cached copy's floor charge without double-counting"
        );
        assert_eq!(
            controller.report().floor,
            base_floor + copy1,
            "floor charge stays held while the copy stays cached"
        );

        // An edited page has a new file_rev, misses the cache, and replaces
        // the superseded revision so only one copy per page stays charged.
        let d2 = docs(&[("HOOKS.md", HOOKS_EDITED)]);
        let w2 = Entry::new(&d2);
        let copy2 = modes::Page::of(&d2["HOOKS.md"]).heap_bytes();
        let edited = fire(&w2, "inv-t2");
        assert_eq!(w2.reads(), 1, "edited file_rev misses and re-reads once");
        assert_ne!(edited["rev"], first["rev"]);
        assert_eq!(
            edited["floor"],
            json!(base_floor + copy2),
            "replacing a page drops the superseded revision and its floor charge"
        );
        assert_eq!(
            controller.report().floor,
            base_floor + copy2,
            "only the latest revision stays charged after replacement"
        );

        // While an in-flight row holds the previous cached copy and another
        // row replaces the cache entry, both live copies stay charged until
        // the in-flight row drops its reference.
        let overlap = entry_row(
            &w2,
            Some(&controller),
            Some(&modules),
            "HOOKS.md",
            "inv-t3",
            |_| {
                let inner = fire(&w1, "inv-t4")["floor"].clone();
                json!({"inner": inner, "outer_after_replace": controller.report().floor})
            },
        );
        assert_eq!(
            overlap["inner"],
            json!(base_floor + copy2 + copy1),
            "both the replaced in-flight copy and the new cached copy are charged"
        );
        assert_eq!(
            overlap["outer_after_replace"],
            json!(base_floor + copy2 + copy1),
            "the replaced copy's charge stays held until the in-flight row drops it"
        );
        assert_eq!(
            controller.report().floor,
            base_floor + copy1,
            "once the in-flight row ends, only the cached copy remains charged"
        );

        // Dropping the workspace module cache (eviction / unregister) releases
        // every cached page copy and its floor charge.
        drop(modules);
        assert_eq!(
            controller.report().floor,
            base_floor,
            "dropping WorkspaceModules releases every cached page floor charge"
        );
    }

    /// Validated preludes are cached in `WorkspaceModules` across warm fires,
    /// while an invalid prelude is never cached and still refuses `prelude_invalid`.
    #[test]
    fn a_warm_fire_caches_valid_prelude_and_refuses_invalid_prelude() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        let valid_prelude = "def helper(x):\n    return x\n";
        let mut f1 = fire_frame(1);
        f1.insert("prelude".into(), json!(valid_prelude));
        let out1 = rows(&serve_line(&reg, Some(&canonical), &f1, Rev::V3));
        assert_eq!(out1[0]["result"], "ok", "{out1:?}");

        let limits = EvalLimits::default();
        let key = format!(
            "{}:{}:{}",
            blake3::hash(valid_prelude.as_bytes()).to_hex(),
            limits.fuel,
            limits.mem
        );
        let modules = reg.modules(&canonical);
        assert!(
            modes::ModuleCache::prelude_ok(&*modules, &key),
            "first fire cached the validated prelude key"
        );

        let mut f2 = fire_frame(2);
        f2.insert("prelude".into(), json!(valid_prelude));
        let out2 = rows(&serve_line(&reg, Some(&canonical), &f2, Rev::V3));
        assert_eq!(out2[0]["result"], "ok", "{out2:?}");

        let mut bad = fire_frame(3);
        bad.insert("prelude".into(), json!("def broken(:\n"));
        let out_bad = rows(&serve_line(&reg, Some(&canonical), &bad, Rev::V3));
        assert_eq!(out_bad[0]["result"], "refused", "{out_bad:?}");
        assert_eq!(
            out_bad[0]["fault"]["class"], "prelude_invalid",
            "{out_bad:?}"
        );
    }

    /// The row runs after its lease has ended: with a controller behind the
    /// generation, no body is pinned while the block executes, and a second
    /// lease taken from inside the row is admitted.
    #[test]
    fn a_mode_row_runs_with_no_lease_held() {
        use crate::raw_store::RawStore;
        use crate::residency::{catalog::Catalog, controller::Controller};
        let backing = tempfile::tempdir().unwrap();
        let store = RawStore::new(backing.path()).unwrap();
        // One byte of allowance: a held body excludes every other.
        let controller = Controller::new(1);
        let docs = crate::entry_fixture::docs(&[("HOOKS.md", HOOKS), ("other.md", "# Other\n")]);
        let world = Catalog::capture(&docs, &controller, &store).unwrap();
        let expected = modes::Page::of(&docs["HOOKS.md"]);
        drop(docs);
        let row = entry_row(&world, None, None, "HOOKS.md", "inv-t0", |page| {
            assert_eq!(*page, expected);
            let report = controller.report();
            let nested = model::catalog::read(&world, "other.md", |other| other.raw.len());
            json!({"pinned": report.pinned, "nested": nested.is_ok()})
        });
        assert_eq!(
            row,
            json!({"pinned": 0, "nested": true}),
            "the page's lease ended before the row ran"
        );
    }

    /// Under a residency host the row's copy of its page is a floor charge
    /// on the controller for exactly the row's life (merkle-spec §6.8).
    #[test]
    fn a_mode_rows_page_copy_is_charged_while_the_row_runs() {
        use crate::residency::controller::Controller;
        let docs = crate::entry_fixture::docs(&[("HOOKS.md", HOOKS)]);
        let world = crate::entry_fixture::Entry::new(&docs);
        let controller = Controller::new(0);
        let copy = modes::Page::of(&docs["HOOKS.md"]).heap_bytes();
        assert!(copy > 0, "the page copy's census is not empty");
        // Another floor already held, so the ledger's floor table neither
        // grows for the row's charge nor shrinks when it ends.
        let _other = controller.charge_floor(1).unwrap();
        let before = controller.report().floor;
        let during = entry_row(
            &world,
            Some(&controller),
            None,
            "HOOKS.md",
            "inv-t0",
            |_| json!(controller.report().floor),
        );
        assert_eq!(
            during,
            json!(before + copy),
            "the row runs with its page copy charged"
        );
        assert_eq!(
            controller.report().floor,
            before,
            "the charge ends with the row"
        );
    }

    /// A page the pinned generation holds and cannot lend refuses THAT row,
    /// classed, and the block never runs — not against the workspace file,
    /// not at all.
    #[test]
    fn a_page_the_pinned_generation_cannot_lend_refuses_its_own_row() {
        use crate::entry_fixture::{Entry, Fault, docs};
        let docs = docs(&[("HOOKS.md", HOOKS)]);
        let world = Entry::new(&docs);
        for (fault, class) in [
            (Fault::Backing, "io_error"),
            (Fault::Transient, "workspace_busy"),
        ] {
            world.fail(fault);
            let row = entry_row(&world, None, None, "HOOKS.md", "inv-t0", |_| {
                panic!("{fault:?}: the row ran without its pinned page")
            });
            assert_eq!(row["result"], "refused", "{fault:?}: {row:#}");
            assert_eq!(row["fault"]["class"], class, "{fault:?}: {row:#}");
            assert_eq!(row["page"], "HOOKS.md");
            assert_eq!(row["invocation"], "inv-t0");
            assert!(
                row["fault"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("HOOKS.md")),
                "{fault:?}: the reason names the member: {row:#}"
            );
        }
        // The sibling row of the same submission still answers for itself.
        world.fail(Fault::None);
        assert_eq!(
            entry_row(&world, None, None, "HOOKS.md", "inv-t1", |_| json!("ran")),
            json!("ran")
        );
    }

    /// A fire-only submission answers while another seat holds the resident
    /// domain memo — the state every currency pass on the workspace leaves
    /// the memo in across the extent-refresh floor. Before this law the entry
    /// borrowed the memo for a bracket no mode row ever opens and drove the
    /// pass itself, and this call parked past the host's 10 s deadline.
    #[test]
    fn a_fire_answers_while_the_memo_is_held() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        // Another seat mid-pass: the memo stays held for the whole call.
        let memo = reg.domain_cache(&canonical);
        let _held = memo.lock().unwrap_or_else(PoisonError::into_inner);

        let (tx, rx) = std::sync::mpsc::channel();
        let fire = {
            let reg = Arc::clone(&reg);
            let canonical = canonical.clone();
            std::thread::spawn(move || {
                let line = serve_line(&reg, Some(&canonical), &fire_frame(1), Rev::V3);
                let _ = tx.send(line);
            })
        };
        let line = rx.recv_timeout(Duration::from_secs(5)).expect(
            "a fire-only submission must answer while the memo is held: it borrows \
             no memo and drives no currency pass",
        );
        fire.join().expect("the fire thread panicked");
        let rows = rows(&line);
        assert_eq!(rows[0]["result"], "ok", "{rows:?}");
        assert_eq!(
            rows[0]["value"],
            json!({"deny": "no stash", "saw": "PreToolUse"}),
            "the block ran and answered: {rows:?}"
        );
    }

    /// The slow-op line names the phase that held the op (the 10 s `run` of
    /// card `mrd-slow-op-line-names-phase`): a `load` parked behind another
    /// seat's memo hold prints a line whose ledger carries that wait, inside
    /// the entry world that contains it, and when the op began. The threshold
    /// is lowered on this thread so the hold need not last 5 s.
    #[test]
    fn a_slow_run_names_the_wait_that_held_it() {
        use crate::server::slow_op_test::{LINES, THRESHOLD};
        const HOLD: Duration = Duration::from_millis(300);

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");
        THRESHOLD.with(|t| t.set(Some(HOLD / 2)));

        // Fast first: under the threshold nothing prints.
        rows(&serve_line(&reg, Some(&canonical), &load_frame(1), Rev::V3));
        assert!(
            LINES.with(|l| l.borrow().is_empty()),
            "an op under the threshold prints no line"
        );

        // Another seat holds the memo across the load's entry.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = {
            let reg = Arc::clone(&reg);
            let canonical = canonical.clone();
            std::thread::spawn(move || {
                let memo = reg.domain_cache(&canonical);
                let guard = memo.lock().unwrap_or_else(PoisonError::into_inner);
                held_tx.send(()).unwrap();
                std::thread::sleep(HOLD);
                drop(guard);
            })
        };
        held_rx.recv().unwrap();
        let before = std::time::SystemTime::now();
        rows(&serve_line(&reg, Some(&canonical), &load_frame(2), Rev::V3));
        holder.join().expect("the holder thread panicked");

        let lines = LINES.with(|l| l.borrow().clone());
        assert_eq!(lines.len(), 1, "one slow op, one line: {lines:#?}");
        let line = &lines[0];
        assert!(
            line.starts_with("registry: slow op run duration_us="),
            "{line}"
        );
        let field = |name: &str| -> u64 {
            let at = line
                .find(&format!("{name}="))
                .unwrap_or_else(|| panic!("no `{name}=` in: {line}"));
            line[at + name.len() + 1..]
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|digits| digits.parse().ok())
                .unwrap_or_else(|| panic!("`{name}=` carries no number in: {line}"))
        };
        let hold_us = u64::try_from(HOLD.as_micros()).unwrap();
        // The memo wait is what held it, and the line says so.
        let wait = field("memo.wait");
        assert!(
            wait >= hold_us * 9 / 10,
            "memo.wait={wait} us does not carry the {hold_us} us hold: {line}"
        );
        // Contained in the entry world, which is contained in the op.
        let world = field("run.world");
        assert!(
            world >= wait,
            "run.world={world} < memo.wait={wait}: {line}"
        );
        assert!(field("duration_us") >= world, "{line}");
        assert!(
            line.contains(" currency."),
            "the currency arm is named: {line}"
        );
        assert!(line.contains(" run.row="), "the row is named: {line}");
        // Every dispatch step of a mode submission is named, so a wait
        // outside the memo and the world still lands on a phase.
        for step in ["run.gate", "run.sink", "run.modules", "run.release"] {
            assert!(
                line.contains(&format!("{step}=")),
                "{step} is named: {line}"
            );
        }
        // Started within the call, to the millisecond.
        let since_epoch = |t: std::time::SystemTime| {
            u64::try_from(t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap()
        };
        let started = field("started_unix_ms");
        assert!(
            // One millisecond of slack below: wall clock and the monotonic
            // clock the duration is read from are separate clocks.
            (since_epoch(before).saturating_sub(1)..=since_epoch(before) + 50).contains(&started),
            "started_unix_ms={started} is not when the op began: {line}"
        );
    }

    /// The two halves of the law on one workspace: a fire runs the resident
    /// corpus AS IT IS and names the rev that ran; a load freshens the
    /// resident engine, and the fire after it runs the edited block.
    #[test]
    fn a_fire_runs_the_resident_corpus_and_a_load_freshens_it() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        let first = rows(&serve_line(&reg, Some(&canonical), &fire_frame(1), Rev::V3));
        assert_eq!(first[0]["value"]["deny"], "no stash", "{first:?}");
        let rev_before = first[0]["rev"]["block"]
            .as_str()
            .expect("a fire row names the block rev that ran")
            .to_owned();

        // A foreign edit lands. Nothing folds it: this fixture runs no
        // prewarm sweep, and no read has been served since.
        write(ws.join("HOOKS.md"), HOOKS_EDITED).unwrap();

        let stale = rows(&serve_line(&reg, Some(&canonical), &fire_frame(2), Rev::V3));
        assert_eq!(
            stale[0]["value"]["deny"], "no stash",
            "a fire drives no currency pass: the resident corpus answers: {stale:?}"
        );
        assert_eq!(
            stale[0]["rev"]["block"], rev_before,
            "and the row names the bytes that ran"
        );

        // A load is the resolver's question and freshens the resident engine.
        let loaded = rows(&serve_line(&reg, Some(&canonical), &load_frame(3), Rev::V3));
        assert!(
            loaded[0]["loaded"]
                .as_array()
                .is_some_and(|l| !l.is_empty()),
            "the load answered the page's declarations: {loaded:?}"
        );

        let fresh = rows(&serve_line(&reg, Some(&canonical), &fire_frame(4), Rev::V3));
        assert_eq!(
            fresh[0]["value"]["deny"], "no stash, no push",
            "the fire after a load runs the edited block: {fresh:?}"
        );
        assert_ne!(fresh[0]["rev"]["block"], rev_before);
    }

    const HOOKS_BORN_CARD: &str = "\
---
caps: [md.create]
---

# Hooks

```starlark
declare(on = \"Join\")

def run(event):
    short = event[\"short\"]
    create(path = \"agents/\" + short + \"/\" + short + \".md\", body = \"# Card\\n\")
```
^born-card
";

    /// A `mode: fire` birth (like `HOOKS.md#born-card`) rides the workspace's
    /// resident `DoorPlane` + `ResidentDoor` (`door.vouched`) rather than
    /// falling through to process-local `WRITE_CACHES`, overlays its born leaf
    /// into `Registry::domain_cache`, and skips a second `flock.hold.run`
    /// acquisition on `HOOKS.md`.
    #[test]
    fn a_fire_birth_rides_the_resident_door_and_does_not_reacquire_run_flock() {
        use crate::server::slow_op_test::{LINES, THRESHOLD};

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS_BORN_CARD)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        LINES.with(|l| l.borrow_mut().clear());
        THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));

        let fire = frame(
            1,
            &json!([{
                "page": "HOOKS.md",
                "block": "born-card",
                "mode": "fire",
                "input": {"short": "abc12345"},
            }]),
        );
        let out = rows(&serve_line(&reg, Some(&canonical), &fire, Rev::V3));
        THRESHOLD.with(|t| t.set(None));

        assert_eq!(out[0]["result"], "ok", "{out:?}");
        assert_eq!(out[0]["applied"][0]["result"], "born", "{out:?}");
        assert!(
            ws.join("agents/abc12345/abc12345.md").exists(),
            "the born file landed on disk"
        );

        let lines = LINES.with(|l| l.borrow().clone());
        assert_eq!(lines.len(), 1, "one op, one ledger line: {lines:#?}");
        let line = &lines[0];
        assert!(
            line.contains("door.vouched="),
            "the birth observed through the resident door (vouched), not WRITE_CACHES: {line}"
        );
        assert!(
            !line.contains("flock.hold.run="),
            "a birth-only fire does not re-acquire write.lock for the declaring page: {line}"
        );

        // Resident memo already carries the born leaf (no floor sweep needed).
        let memo = reg.domain_cache(&canonical);
        let resident_root = memo
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .overlay_root()
            .expect("resident memo has an overlay root");
        let disk_root = fs::domain_fold(&fs::WorkspaceRoot(canonical)).expect("disk fold");
        assert_eq!(
            resident_root, disk_root,
            "the birth overlaid its leaf directly into the resident memo"
        );
    }

    /// A `mode: fire` birth (`HOOKS.md#born-card`) after an external bulk
    /// burst exceeding `SETTLE_MAX_MOVERS` splits every step inside
    /// `flock.hold.door` onto the slow-op ledger: watcher probe, settle
    /// snapshot + deferred reconcile, disk land, memo overlay, and ring
    /// commit/follow.
    #[test]
    fn a_fire_birth_slow_op_splits_locked_phases_across_settle_deferral() {
        use crate::server::slow_op_test::{LINES, THRESHOLD};

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let mut files: Vec<(String, String)> = vec![("HOOKS.md".into(), HOOKS_BORN_CARD.into())];
        for i in 0..20 {
            files.push((format!("doc_{i:02}.md"), format!("# Doc {i}\n\nv1\n")));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_str()))
            .collect();
        let ws = write_ws(home.path(), &refs);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        let ws_root = fs::WorkspaceRoot(canonical.clone());
        let ring = reg.ring(&canonical);
        let (_baseline, _seq0) = ring.prime(&ws_root, &reg).expect("prime ring");

        // External bulk burst (> SETTLE_MAX_MOVERS = 16) folded into the memo,
        // leaving the watcher baseline behind — the exact Window 3 shape.
        for i in 0..20 {
            write(
                ws.join(format!("doc_{i:02}.md")),
                format!("# Doc {i}\n\nv2\n"),
            )
            .unwrap();
        }
        reg.warm_or_build(&canonical)
            .expect("refresh resident memo past watcher baseline");

        LINES.with(|l| l.borrow_mut().clear());
        THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));

        let fire = frame(
            1,
            &json!([{
                "page": "HOOKS.md",
                "block": "born-card",
                "mode": "fire",
                "input": {"short": "def67890"},
            }]),
        );
        let out = rows(&serve_line(&reg, Some(&canonical), &fire, Rev::V3));
        THRESHOLD.with(|t| t.set(None));

        assert_eq!(out[0]["result"], "ok", "{out:?}");
        assert_eq!(out[0]["applied"][0]["result"], "born", "{out:?}");

        let lines = LINES.with(|l| l.borrow().clone());
        assert_eq!(lines.len(), 1, "one op, one ledger line: {lines:#?}");
        let line = &lines[0];
        for phase in [
            "door.vouched=",
            "write.head.root=",
            "write.head.moves=",
            "write.head.reconcile.deferred=",
            "write.head=",
            "write.land=",
            "write.overlay=",
            "write.commit=",
            "flock.hold.door=",
            "run.row=",
        ] {
            assert!(
                line.contains(phase),
                "expected `{phase}` in birth fire slow-op ledger: {line}"
            );
        }
    }

    const HOOKS_EDIT_PAGE: &str = "\
---
caps: [md.edit]
---

# Hooks

## Notes

initial

```starlark
declare(on = \"Note\")

def run(event):
    append_section(section = \"Notes\", content = \"added\")
```
^add-note
";

    /// A `mode: fire` edit (`md.edit` under `flock.hold.run`) splits every
    /// step inside the locked delta-mint bracket onto the slow-op ledger:
    /// watcher probe, `write.head`, `run.land`, `write.overlay`, and
    /// `write.commit`.
    #[test]
    fn a_fire_edit_slow_op_splits_locked_phases_under_run_flock() {
        use crate::server::slow_op_test::{LINES, THRESHOLD};

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("HOOKS.md", HOOKS_EDIT_PAGE)]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical)
            .expect("the entry pass warms the drawer");

        LINES.with(|l| l.borrow_mut().clear());
        THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));

        let fire = frame(
            1,
            &json!([{
                "page": "HOOKS.md",
                "block": "add-note",
                "mode": "fire",
                "input": {},
            }]),
        );
        let out = rows(&serve_line(&reg, Some(&canonical), &fire, Rev::V3));
        THRESHOLD.with(|t| t.set(None));

        assert_eq!(out[0]["result"], "ok", "{out:?}");
        assert_eq!(out[0]["applied"][0]["result"], "edited", "{out:?}");

        let lines = LINES.with(|l| l.borrow().clone());
        assert_eq!(lines.len(), 1, "one op, one ledger line: {lines:#?}");
        let line = &lines[0];
        for phase in [
            "door.vouched=",
            "write.head.root=",
            "write.head=",
            "run.land=",
            "write.overlay=",
            "write.commit=",
            "flock.hold.run=",
            "run.row=",
        ] {
            assert!(
                line.contains(phase),
                "expected `{phase}` in edit fire slow-op ledger: {line}"
            );
        }
    }
}
