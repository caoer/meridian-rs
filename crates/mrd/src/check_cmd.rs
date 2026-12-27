//! `mrd check` — the pure read validity verb.
//!
//! ```text
//! mrd check [--core] [--staged] [--commit-gate] [--json] [-- PATH…]
//! ```
//!
//! Runs the convention-free core (layer 0) over the resolved workspace: observe
//! every claim against the current tree, then read the pin plane — the pin verdicts
//! and the anchoring state of every pinned blob — then the armed plane: the armed
//! rows, and every armed `rules/query` run over the snapshot ([`crate::check_armed`],
//! `docs/armed-plane.md` § Part A3). `-- PATH…` limits query rows and pins to those
//! paths; a rule-level finding counts whatever the paths. `status = freshness, check =
//! validity` — this answers "what lies?", writing nothing and minting no receipt.
//!
//! Write history is not assessed: the engine keeps no memory. `check` answers
//! at-rest truth — does the world still match the pins. Every face carries a
//! `write_history: not-assessed` line naming the narrowing (what the green
//! stopped covering; the WHY is docs/`--help` teaching — report-voice pass).
//!
//! Pin colours come from the one pin computer `mrd status`'s lock axis reads —
//! as rows from the resident daemon's `pins` door (`docs/wire-contract.md`
//! § A.13), or coloured in this process when a staged interval diverges from
//! the worktree, an armed query fires, or no daemon serves the workspace.
//!
//! # The interval this verb spans
//! - **`worktree`** — the bytes on disk. Always assessed.
//! - **`staged`** — the bytes the git index carries, assessed whenever it carries
//!   anything the worktree does not: that is the interval a commit records
//!   (`domain_snapshot` reads the worktree; git commits the index). Both passes run
//!   the same reads over different bytes.
//!
//! The exit is worst-of across both intervals, and every refusal names the
//! interval it came from.
//!
//! `--core` names layer 0 explicitly (the default today).
//!
//! # `--commit-gate`
//! Narrows the exit to one interval — the one a commit records — so a finding from
//! the worktree cannot swamp a clean answer about the bytes being committed. It
//! gates on the pin plane alone; the passing word is `pins-hold`.
//!
//! # `--require-pins`
//! A corpus that declares no pin passes the gate: nothing is unknown because
//! nothing was asked, and over zero pins "does the world still match the pins" is
//! vacuously true. A grey pin or an unaskable object store still fails closed. A
//! caller that wants no-coverage to mean refuse says so with `--require-pins` and
//! gets it in the exit code, under its own word (`no-pin-coverage`, never grey's).
//! Opt-in: a fail-closed default would make the gate un-adoptable on every vault
//! that has not started pinning.
//!
//! Read-only. Exit triad:
//! - **0** — green: every claim converged, every pin holds, every pinned blob is
//!   anchored. Under `--commit-gate`: the interval a commit records holds its pins.
//! - **1** — a finding: a drifted claim, a red pin, or an orphaned blob. Grey
//!   rides this leg too: a grey pin or an unaskable object store refuses
//!   `grey(cannot-assess)` — unknown is not clean.
//! - **2** — bad invocation, or an unreadable workspace.
//!
//! # The fence line
//! `fence:` is a proposition about the local checkout's configuration, not the
//! corpus, and it never touches the exit code ([`Fence`]). `$GIT_DIR/hooks` is
//! never a tracked path, so fence coverage is per-checkout and opt-in; a fresh
//! clone being unfenced is a supported state.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use check::{CoreReport, GREY_CANNOT_ASSESS, PinPlane, PinRow, WRITE_HISTORY_NOT_ASSESSED};
use receipt::anchor::{ObjectAnchor, PENDING_ANCHOR_TTL};
use serde_json::{Value, json};

use crate::hook;
use crate::{Fail, Format, current_dir};

/// The finding leg of the triad: the invocation was well-formed, the core found a
/// lie (a chain break or a foreign edit).
const EXIT_FINDING: u8 = 1;

/// Run `mrd check [--core] [--json]`: resolve the workspace and run the layer-0 core, printing
/// the verdict. Errors [`Fail`] exit 2 on a bad invocation or an unreadable workspace/journal;
/// exit 1 when the core reddens (chain break or foreign edit).
#[allow(clippy::too_many_lines)] // top-level verb dispatch: resolve, guard, assess, emit, exit
pub(crate) fn dispatch(args: &[String]) -> Result<(), Fail> {
    let parsed = Check::parse(args)?;
    let cwd = current_dir()?;
    let resolved = crate::resolve::resolve_runtime(workspace::Base::Cwd(&cwd)).map_err(|e| {
        Fail::tool(format!(
            "cannot resolve workspace for {}: {e}",
            cwd.display()
        ))
    })?;
    let canonical = workspace::canonicalize(&resolved.workspace).map_err(|e| {
        Fail::tool(format!(
            "cannot resolve workspace {} ({e})",
            resolved.workspace.display()
        ))
    })?;
    let root = fs::WorkspaceRoot(canonical.clone());

    let domain = fs::domain::Domain::load(&root)
        .map_err(|e| Fail::tool(format!("cannot read the hash domain: {e}")))?;
    let paths = workspace_paths(&canonical, &cwd, &parsed.paths)?;

    let scoped_paths = is_scoped_paths(&paths);
    let scoped_gate = is_scoped_gate(parsed.commit_gate, &paths);
    let bound = crate::check_guard::wall_clock_bound(scoped_gate);
    let _watchdog = crate::check_guard::Watchdog::arm(bound);

    // When a commit changes the hash domain (staged domain config differs from
    // worktree, or is unmerged, a symlink, or a gitlink), do not judge the
    // corpus under a second domain: emit the §12.1 notice and let the commit
    // through without taking CheckSlot or walking the corpus.
    if parsed.staged && staged_domain_changed(&root, &domain) {
        eprintln!("{DOMAIN_CHANGED_NOTICE}");
        if matches!(parsed.format, Format::Json) {
            emit_domain_changed_json(&canonical, parsed.commit_gate, parsed.require_pins);
        }
        return Ok(());
    }

    // One-at-a-time non-blocking slot lock + session-lifetime/wall-clock guard
    // (`docs/status.md` § `mrd check`): refuse `busy` (exit 75) immediately when
    // another unrelated check holds the slot, and die with the caller or
    // wall-clock bound.
    let _slot = crate::check_guard::acquire_slot(parsed.format, &canonical)?;

    // Prepare the armed plane from disk once (only when not `--commit-gate`).
    let prepared_armed = (!parsed.commit_gate).then(|| crate::check_armed::prepare(&root));

    let scoped_built = if scoped_paths {
        match assess_scoped(&root, &domain, &paths, parsed.staged)? {
            ScopedOutcome::Built(built) => Some(*built),
            ScopedOutcome::Fallback(reason) => {
                if parsed.commit_gate {
                    // Keep the scoped wall-clock bound armed across the fallback
                    // so a single-card `--commit-gate -- PATH…` never falls back
                    // into an unbounded whole-corpus build. Callers that want no
                    // bound can pass `MRD_CHECK_TIMEOUT_SECS=0`.
                    let bound_note = match bound {
                        Some(d) => format!("keeping {}s wall-clock bound", d.as_secs()),
                        None => "wall-clock bound disabled (MRD_CHECK_TIMEOUT_SECS=0)".to_owned(),
                    };
                    eprintln!(
                        "mrd check: scoped commit-gate fell back to full lane ({reason}); \
                         {bound_note} (override with MRD_CHECK_TIMEOUT_SECS)"
                    );
                }
                None
            }
        }
    } else {
        None
    };

    let (interval, mut worktree, staged, armed) = if let Some(pin_built) = scoped_built {
        match prepared_armed {
            None => (
                pin_built.interval,
                pin_built.worktree,
                pin_built.staged,
                None,
            ),
            Some(crate::check_armed::Prepared::Settled(armed)) => (
                pin_built.interval,
                pin_built.worktree,
                pin_built.staged,
                Some(armed),
            ),
            Some(crate::check_armed::Prepared::NeedsQueries(pending)) => {
                match pending.eval_via_daemon(&canonical, parsed.format)? {
                    crate::check_armed::DaemonEval::Served(armed) => (
                        pin_built.interval,
                        pin_built.worktree,
                        pin_built.staged,
                        Some(armed),
                    ),
                    crate::check_armed::DaemonEval::NotHeld(pending) => {
                        let probe = if parsed.staged {
                            probe_staged(&root, &domain)
                        } else {
                            StagedProbe::Settled(Interval::NotAsked)
                        };
                        let built = assess_in_process(
                            &root,
                            &domain,
                            probe,
                            &paths,
                            Some(crate::check_armed::Prepared::NeedsQueries(pending)),
                        )?;
                        (built.interval, built.worktree, built.staged, built.armed)
                    }
                    crate::check_armed::DaemonEval::Unavailable(pending) => {
                        crate::engine::voice_degrade(&crate::engine::EngineSource::Ephemeral);
                        let probe = if parsed.staged {
                            probe_staged(&root, &domain)
                        } else {
                            StagedProbe::Settled(Interval::NotAsked)
                        };
                        let built = assess_in_process(
                            &root,
                            &domain,
                            probe,
                            &paths,
                            Some(crate::check_armed::Prepared::NeedsQueries(pending)),
                        )?;
                        (built.interval, built.worktree, built.staged, built.armed)
                    }
                }
            }
        }
    } else {
        // The second interval, only when asked for: absent divergence the two intervals
        // coincide and one pass answers both.
        let probe = if parsed.staged {
            probe_staged(&root, &domain)
        } else {
            StagedProbe::Settled(Interval::NotAsked)
        };

        // Whenever the staged interval does not diverge from the worktree, ask the
        // resident daemon ONLY when it already holds this workspace (`list`), for the
        // pin plane (§ A.13) and — when armed queries fire — for the armed queries on
        // the default entry-current `sql` door (§ A.11).
        match (probe, prepared_armed) {
            (StagedProbe::Settled(mut interval), None) => {
                match crate::pins_lane::DaemonSession::connect_if_held(&canonical, &[])? {
                    crate::pins_lane::HeldDaemon::Held(mut session) => {
                        let plane = session.pins(&canonical, parsed.format)?;
                        crate::voice_excluded_note(&plane.excluded);
                        let stores = mounted_stores(&plane.rows);
                        let mut foreign_cache = check::ForeignAnchoringCache::default();
                        let worktree = assess_rows(
                            &root,
                            &domain,
                            &plane.rows,
                            &stores,
                            &paths,
                            check::LiveSource::Worktree,
                            Some(&mut foreign_cache),
                        )?;
                        let staged = reconcile_coinciding_staged(
                            &root,
                            &domain,
                            &plane.rows,
                            &stores,
                            &paths,
                            &mut interval,
                            &worktree,
                            &mut foreign_cache,
                        )?;
                        (interval, worktree, staged, None)
                    }
                    held @ (crate::pins_lane::HeldDaemon::NotHeld(_)
                    | crate::pins_lane::HeldDaemon::Unavailable) => {
                        if matches!(held, crate::pins_lane::HeldDaemon::Unavailable) {
                            crate::engine::voice_degrade(&crate::engine::EngineSource::Ephemeral);
                        }
                        let built = assess_in_process(
                            &root,
                            &domain,
                            StagedProbe::Settled(interval),
                            &paths,
                            None,
                        )?;
                        (built.interval, built.worktree, built.staged, built.armed)
                    }
                }
            }
            (
                StagedProbe::Settled(mut interval),
                Some(crate::check_armed::Prepared::Settled(armed)),
            ) => match crate::pins_lane::DaemonSession::connect_if_held(&canonical, &[])? {
                crate::pins_lane::HeldDaemon::Held(mut session) => {
                    let plane = session.pins(&canonical, parsed.format)?;
                    crate::voice_excluded_note(&plane.excluded);
                    let stores = mounted_stores(&plane.rows);
                    let mut foreign_cache = check::ForeignAnchoringCache::default();
                    let worktree = assess_rows(
                        &root,
                        &domain,
                        &plane.rows,
                        &stores,
                        &paths,
                        check::LiveSource::Worktree,
                        Some(&mut foreign_cache),
                    )?;
                    let staged = reconcile_coinciding_staged(
                        &root,
                        &domain,
                        &plane.rows,
                        &stores,
                        &paths,
                        &mut interval,
                        &worktree,
                        &mut foreign_cache,
                    )?;
                    (interval, worktree, staged, Some(armed))
                }
                held @ (crate::pins_lane::HeldDaemon::NotHeld(_)
                | crate::pins_lane::HeldDaemon::Unavailable) => {
                    if matches!(held, crate::pins_lane::HeldDaemon::Unavailable) {
                        crate::engine::voice_degrade(&crate::engine::EngineSource::Ephemeral);
                    }
                    let built = assess_in_process(
                        &root,
                        &domain,
                        StagedProbe::Settled(interval),
                        &paths,
                        Some(crate::check_armed::Prepared::Settled(armed)),
                    )?;
                    (built.interval, built.worktree, built.staged, built.armed)
                }
            },
            (
                StagedProbe::Settled(mut interval),
                Some(crate::check_armed::Prepared::NeedsQueries(pending)),
            ) => match crate::pins_lane::DaemonSession::connect_if_held(&canonical, &["sql"])? {
                crate::pins_lane::HeldDaemon::Held(mut session) => {
                    let plane = session.pins(&canonical, parsed.format)?;
                    let armed = pending.eval_via_session(session, &canonical, parsed.format)?;
                    crate::voice_excluded_note(&plane.excluded);
                    let stores = mounted_stores(&plane.rows);
                    let mut foreign_cache = check::ForeignAnchoringCache::default();
                    let worktree = assess_rows(
                        &root,
                        &domain,
                        &plane.rows,
                        &stores,
                        &paths,
                        check::LiveSource::Worktree,
                        Some(&mut foreign_cache),
                    )?;
                    let staged = reconcile_coinciding_staged(
                        &root,
                        &domain,
                        &plane.rows,
                        &stores,
                        &paths,
                        &mut interval,
                        &worktree,
                        &mut foreign_cache,
                    )?;
                    (interval, worktree, staged, Some(armed))
                }
                held @ (crate::pins_lane::HeldDaemon::NotHeld(_)
                | crate::pins_lane::HeldDaemon::Unavailable) => {
                    if matches!(held, crate::pins_lane::HeldDaemon::Unavailable) {
                        crate::engine::voice_degrade(&crate::engine::EngineSource::Ephemeral);
                    }
                    let built = assess_in_process(
                        &root,
                        &domain,
                        StagedProbe::Settled(interval),
                        &paths,
                        Some(crate::check_armed::Prepared::NeedsQueries(pending)),
                    )?;
                    (built.interval, built.worktree, built.staged, built.armed)
                }
            },
            (probe, prepared_armed) => {
                let built = assess_in_process(&root, &domain, probe, &paths, prepared_armed)?;
                (built.interval, built.worktree, built.staged, built.armed)
            }
        }
    };
    // The run ledger is engine state outside every interval (wire-contract
    // §6.1), so the G3 orphan lint reads it once, from disk, for the worktree.
    worktree.report.orphans = check::orphan::orphaned_runs(&root).map_err(|e| {
        Fail::tool(format!(
            "cannot read the run ledger {}: {e}",
            run::executor::RECEIPT_FILE
        ))
    })?;

    let gate = parsed
        .commit_gate
        .then(|| build_gate(&interval, &worktree, staged.as_ref(), parsed.require_pins));

    let armed_findings = armed
        .as_ref()
        .map(|plane| plane.findings(&paths))
        .unwrap_or_default();

    // The checkout's fence coverage — read here, reported below, reachable from no
    // exit path. Taken on every invocation, gated and ungated alike.
    let fence = observe_fence(&canonical);

    emit(
        parsed.format,
        &canonical,
        &worktree.report,
        &interval,
        staged.as_ref(),
        gate.as_ref(),
        &fence,
        armed.as_ref().map(|plane| (plane, paths.as_slice())),
    );

    // Fail closed on an interval that was asked for and could not be read: degrading
    // silently to the worktree answer would be a true statement about the wrong bytes.
    if let Interval::CannotAsk(detail) = &interval {
        return Err(Fail::with_code(
            EXIT_FINDING,
            format!(
                "check refuses ({STAGED}): {GREY_CANNOT_ASSESS} — {detail}; the interval a \
                 commit records could not be read, and a commit nobody could vouch for is not \
                 a verified one"
            ),
        ));
    }

    // The scoped exit reads one interval; the worst-of below answers the corpus-wide
    // question. A gated run never reaches it.
    if let Some(gate) = gate.as_ref() {
        return gate.exit();
    }

    worst_of_exit(&worktree.report, staged.as_ref(), &armed_findings)
}

/// Whether this invocation names bounded non-root workspace paths (`-- PATH…`)
/// so the pin plane can be assessed without walking the whole corpus.
fn is_scoped_paths(paths: &[String]) -> bool {
    !paths.is_empty() && !paths.iter().any(String::is_empty)
}

/// Whether this invocation qualifies for the bounded path-scoped `--commit-gate`
/// wall-clock bound (non-empty `paths`, none naming the workspace root `""`).
fn is_scoped_gate(commit_gate: bool, paths: &[String]) -> bool {
    commit_gate && is_scoped_paths(paths)
}

/// The `-- PATH…` operands as workspace-relative paths. Absolute or relative to
/// the cwd; a path that no longer exists (a deleted file in a push) is resolved
/// through its parent, so it still names where it was.
///
/// # Errors
/// [`Fail`] exit 2 for a path outside the workspace or with no UTF-8 spelling.
fn workspace_paths(workspace: &Path, cwd: &Path, raw: &[String]) -> Result<Vec<String>, Fail> {
    raw.iter()
        .map(|given| {
            let joined = cwd.join(given);
            let resolved = std::fs::canonicalize(&joined)
                .or_else(|_| {
                    let name = joined
                        .file_name()
                        .ok_or_else(|| std::io::Error::other("no file name"))?;
                    let parent = joined.parent().unwrap_or(Path::new("/"));
                    std::fs::canonicalize(parent).map(|p| p.join(name))
                })
                .unwrap_or(joined);
            let rel = resolved.strip_prefix(workspace).map_err(|_| {
                Fail::tool(format!(
                    "`{given}` is outside the workspace {} — check reads one workspace",
                    workspace.display()
                ))
            })?;
            rel.to_str()
                .map(|s| s.trim_end_matches('/').to_owned())
                .ok_or_else(|| Fail::tool(format!("`{given}` has no UTF-8 spelling")))
        })
        .collect()
}

/// The corpus-wide question's exit: worst-of across intervals — the interval
/// carrying the worst colour answers. Red and grey refuse on the same leg; the
/// reason word tells a finding from an absence of evidence, and every refusal
/// names its interval. `--commit-gate` never reaches here.
///
/// **The SELECTION is worst-of; the LIST is not.** Once an interval is chosen it
/// refuses with every finding it holds, red then grey, because the exit code is
/// one bit and the enumeration is its reason half: a numbered fix-list that drops
/// the greys sends an operator away believing the corpus clean once the reds are
/// fixed (status.md § The findings enumeration is COMPLETE, never worst-of).
///
/// # Errors
/// [`Fail`] exit 1 on the worst finding across the assessed intervals.
fn worst_of_exit(
    worktree: &CoreReport,
    staged: Option<&Assessed>,
    armed: &[String],
) -> Result<(), Fail> {
    let mut intervals: Vec<(&str, &CoreReport)> = vec![(WORKTREE, worktree)];
    if let Some(staged) = staged {
        intervals.push((STAGED, &staged.report));
    }
    let mut refusals = Vec::new();
    for worst in [CoreReport::is_red, CoreReport::cannot_assess] {
        if let Some((label, report)) = intervals
            .iter()
            .find_map(|(label, report)| worst(report).then_some((*label, *report)))
        {
            refusals.push(refusal_list(label, &all_findings(report)));
            break;
        }
    }
    // The armed plane's findings ride beside the core's, never instead of them.
    if !armed.is_empty() {
        refusals.push(refusal_list(ARMED, &armed.join("\n")));
    }
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(Fail::with_code(EXIT_FINDING, refusals.join("\n")))
    }
}

/// The armed plane's label in a refusal.
const ARMED: &str = "armed";

/// Every finding one interval holds, worst-of ORDERED and never worst-of
/// SELECTED: the red lines first, then the grey ones, each keeping the reason
/// word its own plane spelled.
fn all_findings(report: &CoreReport) -> String {
    [report.red_summary(), report.grey_summary()]
        .into_iter()
        .flatten()
        .collect::<Vec<String>>()
        .join("\n")
}

/// The refusal line for a summary that carries N findings: a count, then one
/// finding per line, numbered.
fn refusal_list(label: &str, summary: &str) -> String {
    let findings: Vec<&str> = summary.lines().collect();
    let noun = if findings.len() == 1 {
        "finding"
    } else {
        "findings"
    };
    let mut out = format!("check refuses ({label}) — {} {noun}:", findings.len());
    for (i, finding) in findings.iter().enumerate() {
        let _ = write!(out, "\n  {}. {finding}", i + 1);
    }
    out
}

/// Which interval a commit records, and the scoped question put to it. When the index
/// diverges that is the staged bytes; when it coincides, or there is no repository at
/// all, the worktree is that interval. Either way one interval answers.
fn build_gate<'a>(
    interval: &'a Interval,
    worktree: &'a Assessed,
    staged: Option<&'a Assessed>,
    require_pins: bool,
) -> Gate<'a> {
    let (label, pins) = match (interval, staged) {
        (Interval::Diverges(_), Some(staged)) => (STAGED, &staged.report.pins),
        _ => (WORKTREE, &worktree.report.pins),
    };
    Gate {
        label,
        pins,
        require_pins,
    }
}

/// Print the verdict on the caller's chosen face. One writer for both, so a face
/// can never be given a reading the other was not.
#[allow(clippy::too_many_arguments)] // one writer for both faces, fed every reading
fn emit(
    format: Format,
    workspace: &Path,
    worktree: &CoreReport,
    interval: &Interval,
    staged: Option<&Assessed>,
    gate: Option<&Gate<'_>>,
    fence: &Fence,
    armed: Option<(&crate::check_armed::ArmedPlane, &[String])>,
) {
    match format {
        Format::Json => {
            let mut value = to_json(workspace, worktree, interval, staged, gate, fence);
            if let Some((plane, paths)) = armed {
                let (rules, rows) = plane.json(paths);
                value["red"] = Value::Bool(
                    value["red"].as_bool().unwrap_or(false) || !plane.findings(paths).is_empty(),
                );
                value["rules"] = rules;
                value["armed_rows"] = rows;
                value["paths"] = json!(paths);
            }
            println!("{}", serde_json::to_string_pretty(&value).expect("json"));
        }
        Format::Human => {
            let mut armed_lines = String::new();
            if let Some((plane, paths)) = armed {
                if !paths.is_empty() {
                    let _ = writeln!(
                        armed_lines,
                        "  paths: {} — query rows and pins count under these paths only",
                        crate::capped_sample(paths)
                    );
                }
                armed_lines.push_str(&plane.render(paths, staged.is_some()));
            }
            print!(
                "{}",
                render_human(
                    workspace,
                    worktree,
                    interval,
                    staged,
                    gate,
                    fence,
                    &armed_lines
                )
            );
        }
    }
}

/// The interval a worktree read spans — the bytes on disk.
const WORKTREE: &str = "worktree";

/// The interval a commit spans — the bytes the index carries. One name for it, in
/// the human render, the `--json` face and every refusal.
const STAGED: &str = "staged";

/// The finding colour, spelled once — the chain line, the pin lines and the gate's
/// verdict word all mean the same thing by it.
const RED: &str = "RED";

/// The gated pass. Names the plane that actually answered, and cannot be misread
/// as a claim about write history.
const PINS_HOLD: &str = "pins-hold";

/// What `--commit-gate` reads: one interval decides the exit — the one a commit
/// records — because a finding from the worktree interval would swamp a clean
/// answer about the bytes being committed.
struct Gate<'a> {
    /// Which interval the exit reads. Named in the render and in every refusal.
    label: &'a str,
    /// That interval's pin plane — the only gated plane. A pin is a claim about the bytes being
    /// committed, so it belongs to the interval, not to the history.
    pins: &'a PinPlane,
    /// The caller asked for fail-closed-on-no-coverage (`--require-pins`). Off by
    /// default; see [`NO_COVERAGE`].
    require_pins: bool,
}

/// The refusal word for a corpus that declares no pin at all, under
/// `--require-pins`. Distinct from [`GREY_CANNOT_ASSESS`] on purpose: grey means
/// a question was put and could not be answered, and here none was put.
const NO_COVERAGE: &str = "no-pin-coverage";

impl Gate<'_> {
    /// May this commit proceed? An unread plane is not a clean one. Zero pins is
    /// vacuous truth, not unknown, so the default passes and `--require-pins` is the
    /// caller's opt-in refusal.
    fn permits(&self) -> bool {
        !self.pins.is_red() && !self.pins.cannot_assess() && !self.uncovered()
    }

    /// The corpus declares no pin, and the caller asked to refuse exactly that.
    fn uncovered(&self) -> bool {
        self.require_pins && self.pins.declared == 0
    }

    /// The verdict word — what was read, and what it said.
    fn word(&self) -> &'static str {
        if self.permits() {
            PINS_HOLD
        } else if self.pins.is_red() {
            RED
        } else if self.uncovered() {
            NO_COVERAGE
        } else {
            GREY_CANNOT_ASSESS
        }
    }

    /// Why — the half of the answer the exit code cannot carry.
    fn detail(&self) -> String {
        if self.permits() {
            return "every pin in the interval holds and every pinned blob is durably \
                 anchored; write history is not assessed"
                .to_string();
        }
        // Before the pin findings, because it is not one: there is nothing in this
        // corpus to be right or wrong.
        if self.uncovered() {
            return "this corpus declares no pin at all, so the gate had nothing to read — \
                    you asked for --require-pins, which refuses exactly that. Without the \
                    flag this is a PASS: over zero pins, `does the world still match the \
                    pins` is vacuously true"
                .to_string();
        }
        if let Some(pin) = self.pins.red.first().or_else(|| self.pins.grey.first()) {
            return format!("pin: {}", pin_line(pin));
        }
        if let Some(orphan) = self.pins.orphaned.first() {
            return format!(
                "{}: {} objects.{} ({}) is reachable from no ref, and the file hashes to {} now \
                 — no commit will anchor it",
                orphan.state.word(),
                orphan.src_path,
                orphan.key,
                orphan.blob_sha,
                orphan.live
            );
        }
        self.pins.cannot_ask.clone().unwrap_or_default()
    }

    /// The scoped exit — the closed triad, over one interval. `0` the pins hold;
    /// `1` they do not, or could not be assessed; `2` never comes from here, since
    /// a bad invocation is refused before any interval is read.
    ///
    /// # Errors
    /// [`Fail`] exit 1 when the interval's pin plane refuses or cannot be read.
    fn exit(&self) -> Result<(), Fail> {
        if self.permits() {
            return Ok(());
        }
        Err(Fail::with_code(
            EXIT_FINDING,
            format!(
                "check refuses ({}): {} — {}",
                self.label,
                self.word(),
                self.detail()
            ),
        ))
    }
}

// ── the fence line — the checkout, not the corpus ─────────────────────────────

/// The clause every fence line carries, spelled once so the two faces cannot drift
/// apart on the claim this reading rests on.
const FENCE_REPORTED: &str = "REPORTED, never gated on — fence coverage is a property of this \
                              local checkout and not of the corpus, so this line does not move \
                              check's exit";

/// What the local checkout's fence looks like — a reading beside the verdict, never
/// part of it. Fence coverage is a proposition about the local checkout's
/// configuration, a different subject on a different axis.
struct Fence {
    /// The one word for this checkout: [`hook::Coverage::word`] when the root can carry a fence,
    /// [`hook::Unfenceable::word`] when it cannot. Never re-spelled here.
    word: &'static str,
    /// What was observed, and what can be done about it.
    teaching: String,
    /// The door plane, or `None` when this root has none. Doors can disagree, so the
    /// set's one word is not the whole reading.
    ///
    /// `None` rather than an empty list for a root the fence cannot reach: a
    /// submodule or a non-repository has no hook directory to read, which is not
    /// the same fact as a hook directory read and found empty.
    doors: Option<Vec<FenceDoor>>,
    /// How many of those doors carry a fence this engine's line wrote — the coverage axis,
    /// blind to currency ([`hook::Coverage::fenced_doors`]); whether a door is current is
    /// [`Fence::word`]'s claim, never this one's.
    fenced: usize,
}

/// One door of the install set, as this face reports it.
struct FenceDoor {
    /// The hook's git name — one of [`hook::FENCED_HOOKS`].
    name: &'static str,
    /// This door's own state word, from [`hook::Door::word`].
    word: &'static str,
    /// The generation this file declares, never the asking engine's.
    version: Option<u32>,
}

/// Read the checkout's fence state. It cannot fail into the exit: every outcome of
/// the survey is a [`Fence`] to report, so no branch here produces a value a caller
/// could turn into a [`Fail`].
fn observe_fence(workspace: &Path) -> Fence {
    match hook::status(workspace) {
        Ok(coverage) => {
            let fenced = coverage.fenced_doors();
            Fence {
                word: coverage.word(),
                // `Coverage::teaching` is silent on the two agreed states; this reader did not ask
                // for a fence report, so those states are worded here.
                teaching: coverage
                    .teaching()
                    .unwrap_or_else(|| agreed_teaching(fenced)),
                doors: Some(
                    coverage
                        .doors
                        .iter()
                        .map(|door| FenceDoor {
                            name: door.name,
                            word: door.word(),
                            version: door.version(),
                        })
                        .collect(),
                ),
                fenced,
            }
        }
        // A root the fence cannot reach is reported with its observed reason word and its
        // teaching — never as a bare absence, and never as a refusal.
        Err(refusal) => Fence {
            word: refusal.word(),
            teaching: refusal.teaching(),
            doors: None,
            fenced: 0,
        },
    }
}

/// The two states [`hook::Coverage::teaching`] leaves unworded, said here because
/// this face speaks to a reader who did not ask for a fence report.
fn agreed_teaching(fenced: usize) -> String {
    // The count is already in the line; each of these says the why the count cannot.
    if fenced == 0 {
        "`$GIT_DIR/hooks` is never a tracked path, so no clone, fetch or pull carries a fence \
         and a fresh checkout is unfenced BY DESIGN — `mrd skill hook` emits what to place to \
         fence this one, per checkout and opt-in"
            .to_owned()
    } else {
        "this checkout is fully fenced, at the generation this engine writes".to_owned()
    }
}

/// The fence line(s) on the human face: the checkout's coverage, then the doors when
/// it has any. Two lines rather than one — the set's word cannot carry which door
/// disagrees. On the first line the count is coverage, the set word is currency.
fn fence_lines(fence: &Fence) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    // The teachings come from two different types and only some of them end in a full stop;
    // trimming here keeps one render grammar over both.
    let teaching = fence.teaching.trim_end_matches('.');
    match &fence.doors {
        Some(doors) => {
            let _ = writeln!(
                out,
                "  fence: {} — {} of {} doors carry this engine's fence marker, at any \
                 generation; {teaching} · {FENCE_REPORTED}",
                fence.word,
                fence.fenced,
                doors.len()
            );
            let _ = writeln!(
                out,
                "  fence doors: {}",
                doors
                    .iter()
                    .map(|door| format!("{} {}", door.name, door.word))
                    .collect::<Vec<_>>()
                    .join(" · ")
            );
        }
        // No door plane, so no door line: an absence is not an empty reading of something.
        None => {
            let _ = writeln!(
                out,
                "  fence: {} — {teaching} · {FENCE_REPORTED}",
                fence.word
            );
        }
    }
    out
}

/// The fence block on the `--json` face.
///
/// The door-plane keys are absent when there is no door plane — this face's own law,
/// stated at [`interval_json`]: an absent field reads as "not checked". A `null`
/// would say the doors were read and came back as nothing.
fn fence_json(fence: &Fence) -> Value {
    let mut value = json!({
        "state": fence.word,
        "fenceable": fence.doors.is_some(),
        "teaching": fence.teaching,
        // What this engine writes, beside what the files declare (per door below).
        "engine_version": hook::FENCE_VERSION,
        // Machine-readable: a consumer must be able to read off this face that the
        // block did not decide the exit.
        "gates_the_exit": false,
    });
    if let Some(doors) = &fence.doors {
        value["doors"] = doors
            .iter()
            .map(|door| {
                json!({
                    "name": door.name,
                    "state": door.word,
                    "fence_version": door.version,
                })
            })
            .collect::<Vec<Value>>()
            .into();
        // The population beside the reading: "one door fenced" means one thing out
        // of three and something else out of one.
        value["fenced_doors"] = json!(fence.fenced);
        value["total_doors"] = json!(doors.len());
    }
    value
}

/// One interval's verdict, with the paths that made it a separate interval.
struct Assessed {
    /// The domain paths whose index bytes differ from the worktree's — empty for
    /// the worktree interval itself.
    paths: Vec<String>,
    report: CoreReport,
}

/// What was asked about the second interval, and what came back. Each outcome is a
/// different fact about this run, so none is rendered as another's silence.
enum Interval {
    /// `--staged` was not passed: the index was never read, and this answer is about
    /// the worktree only — said out loud in the render.
    NotAsked,
    /// Asked, and this workspace is not a git repository, so no index exists to record
    /// anything. A supported state, not a degradation.
    NoRepository,
    /// Asked, and the index carries nothing the worktree does not — one pass
    /// answers both intervals. A fact about this run, not an absence.
    Coincides,
    /// Asked, and the index carries other bytes for these paths.
    Diverges(StagedBytes),
    /// Asked inside a repository, and git could not be asked. Refuses.
    CannotAsk(String),
}

/// The staged interval's own bytes: the overlaid snapshot, the paths that
/// diverge, the paths known absent from the active index, and excluded paths
/// known present in the active index (e.g. deleted only on disk).
struct StagedBytes {
    paths: Vec<String>,
    files: fs::DomainFiles,
    removed: BTreeSet<String>,
    present_extra: BTreeSet<String>,
    excluded_divergence: Vec<git::StagedPath>,
}

/// Ambient existence view for the staged interval: paths known absent from the
/// active `GIT_INDEX_FILE` answer `Some(false)` even while a copy still sits on
/// disk; paths present in the staged corpus or known indexed outside the hash
/// domain answer `Some(true)` even when deleted unstaged on disk; all other
/// paths delegate to the worktree.
#[derive(Debug)]
struct StagedAmbientDisk<'a> {
    worktree: &'a fs::WorkspaceRoot,
    absent_in_index: &'a BTreeSet<String>,
    present_in_index: &'a model::Docs,
    present_in_index_extra: &'a BTreeSet<String>,
}

impl model::AmbientDisk for StagedAmbientDisk<'_> {
    fn exists(&self, rel: &str) -> Option<bool> {
        if self.absent_in_index.contains(rel) {
            return Some(false);
        }
        if self.present_in_index.contains_key(rel) || self.present_in_index_extra.contains(rel) {
            return Some(true);
        }
        self.worktree.exists(rel)
    }
}

/// Everything the in-process lane read.
struct Built {
    interval: Interval,
    worktree: Assessed,
    staged: Option<Assessed>,
    armed: Option<crate::check_armed::ArmedPlane>,
}

/// Result of the bounded path-scoped `--commit-gate -- PATH…` fast path.
enum ScopedOutcome {
    /// Answered within bounded scope.
    Built(Box<Built>),
    /// Could not settle within bounded scope (`PATH…` expanding past the
    /// small-batch threshold, or a spelling too many pages answer); fall back to the standard daemon-or-in-process
    /// lane while keeping the scoped wall-clock bound armed.
    Fallback(String),
}

/// Bounded path-scoped pin assessment (`-- PATH…`, with or without
/// `--staged`/`--commit-gate`): reads only the markdown holders under `paths`
/// and the pages their `meridian-lock` blocks pin (ambient and bound mounted
/// roots), without parsing the whole corpus or entering the `.build` gate. A
/// target that is not a served page at its exact path is looked up by name
/// ([`resolution_candidates`]). Only queries git for staged divergence when
/// `staged` is true.
#[allow(clippy::too_many_lines)] // linear staged+worktree assembly over bounded paths
fn assess_scoped(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    paths: &[String],
    staged: bool,
) -> Result<ScopedOutcome, Fail> {
    const MAX_SCOPED_HOLDERS: usize = 64;

    let scoped_phase = timing::phase("check.scoped");
    let mut worktree_holder_paths = BTreeSet::new();
    for rel in paths {
        collect_md_under(&root.0, domain, rel, &mut worktree_holder_paths)?;
        if worktree_holder_paths.len() > MAX_SCOPED_HOLDERS {
            scoped_phase.stop();
            return Ok(ScopedOutcome::Fallback(format!(
                "more than {MAX_SCOPED_HOLDERS} holders under PATH"
            )));
        }
    }

    let repo = git::Repo::at(&root.0);
    let mut div_map: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    let mut git_status: Option<Interval> = None;
    if staged {
        match repo.staged_divergence_paths(paths) {
            Ok(entries) => {
                for (rel, bytes) in entries {
                    div_map.insert(rel, bytes);
                }
            }
            Err(git::GitFail::NotARepo { .. }) => git_status = Some(Interval::NoRepository),
            Err(other) => git_status = Some(Interval::CannotAsk(other.to_string())),
        }
    }

    let mut unserved: BTreeMap<String, String> = BTreeMap::new();
    let mut worktree_in_domain = model::Docs::new();
    let mut excluded_holders = model::Docs::new();
    let mut declined_holders: Vec<String> = Vec::new();
    for rel in &worktree_holder_paths {
        let excluded = domain.exclusion(Path::new(rel));
        if excluded == Some(fs::domain::ExclusionReason::CustomIgnore) {
            declined_holders.push(rel.clone());
        }
        let bytes = match std::fs::read(root.0.join(rel)) {
            Ok(bytes) => bytes,
            // An unreadable page outside the hash domain is skipped, as
            // `excluded_holders` skips it in the whole check.
            Err(e) if is_absent(&e) || excluded.is_some() => continue,
            Err(e) => {
                scoped_phase.stop();
                return Err(Fail::tool(format!("cannot read `{rel}`: {e}")));
            }
        };
        if excluded.is_none() {
            parse_scoped_doc(rel, bytes, &mut worktree_in_domain, &mut unserved);
        } else if let Ok(text) = String::from_utf8(bytes) {
            let doc = model::build(text.clone(), syntax::parse(&text));
            excluded_holders.insert(rel.clone(), std::sync::Arc::new(doc));
        }
    }

    let mut staged_in_domain: model::Docs = if staged {
        worktree_in_domain.clone()
    } else {
        model::Docs::new()
    };
    let mut staged_excluded_holders: model::Docs = if staged {
        excluded_holders.clone()
    } else {
        model::Docs::new()
    };
    if staged {
        for (rel, opt_bytes) in &div_map {
            if !is_md_path(rel) {
                continue;
            }
            if domain.contains(Path::new(rel)) {
                match opt_bytes {
                    Some(bytes) => {
                        parse_scoped_doc(rel, bytes.clone(), &mut staged_in_domain, &mut unserved);
                    }
                    None => {
                        staged_in_domain.remove(rel);
                    }
                }
            } else {
                match opt_bytes {
                    Some(bytes) => {
                        if let Ok(text) = String::from_utf8(bytes.clone()) {
                            let doc = model::build(text.clone(), syntax::parse(&text));
                            staged_excluded_holders.insert(rel.clone(), std::sync::Arc::new(doc));
                        } else {
                            staged_excluded_holders.remove(rel);
                        }
                    }
                    None => {
                        staged_excluded_holders.remove(rel);
                    }
                }
            }
        }
        if staged_in_domain.len() + staged_excluded_holders.len() > MAX_SCOPED_HOLDERS {
            scoped_phase.stop();
            return Ok(ScopedOutcome::Fallback(format!(
                "more than {MAX_SCOPED_HOLDERS} staged holders under PATH"
            )));
        }
    }

    let (mount_set, bound_roots) = bind_mount_table_headers();
    let mut ambient_targets: BTreeSet<String> = BTreeSet::new();
    let mut mounted_targets: BTreeMap<addr::MountName, BTreeSet<String>> = BTreeMap::new();
    for doc in worktree_in_domain
        .values()
        .chain(staged_in_domain.values())
        .chain(excluded_holders.values())
        .chain(staged_excluded_holders.values())
    {
        for item in view::read_face::page_lock_items(doc) {
            if item.lock_refusal.is_some() {
                continue;
            }
            let Ok(parsed_addr) = addr::Addr::parse(&item.to_path) else {
                continue;
            };
            match parsed_addr.root() {
                None => {
                    ambient_targets.insert(item.to_path);
                }
                Some(mount_name) => {
                    if bound_roots.contains_key(mount_name) {
                        mounted_targets
                            .entry(mount_name.clone())
                            .or_default()
                            .insert(parsed_addr.path().to_owned());
                    }
                }
            }
        }
    }

    if staged && git_status.is_none() && !ambient_targets.is_empty() {
        let target_list: Vec<String> = ambient_targets
            .iter()
            .filter(|rel| is_corpus_spelling(rel))
            .cloned()
            .collect();
        match repo.staged_divergence_paths(&target_list) {
            Ok(entries) => {
                for (rel, bytes) in entries {
                    div_map.entry(rel).or_insert(bytes);
                }
            }
            Err(other) => git_status = Some(Interval::CannotAsk(other.to_string())),
        }
    }

    // One interval's documents: the holders, then the pages the pins name
    // exactly. A target neither interval settles that way goes through the
    // resolver's other rules, over the pages that could answer them.
    let mut worktree_docs = worktree_in_domain.clone();
    load_targets(
        root,
        domain,
        "",
        &ambient_targets,
        &mut worktree_docs,
        &mut unserved,
    )?;
    let mut staged_docs = staged_in_domain.clone();
    overlay_targets(
        domain,
        &ambient_targets,
        &div_map,
        &worktree_docs,
        &mut staged_docs,
    );

    // Exclude holders and targets absent from the active GIT_INDEX_FILE from
    // the staged interval before unresolved lookup and colouring, and record
    // excluded targets known present in the index (e.g. deleted only on disk).
    let mut absent_in_index: BTreeSet<String> = div_map
        .iter()
        .filter(|(_, bytes)| bytes.is_none())
        .map(|(rel, _)| rel.clone())
        .collect();
    let present_in_index_extra: BTreeSet<String> = div_map
        .iter()
        .filter(|(rel, bytes)| bytes.is_some() && !domain.contains(Path::new(rel)))
        .map(|(rel, _)| rel.clone())
        .collect();
    let mut index_checked: BTreeMap<String, bool> = div_map
        .iter()
        .map(|(rel, bytes)| (rel.clone(), bytes.is_some()))
        .collect();
    let mut unindexed_diverged: BTreeSet<String> = BTreeSet::new();
    if staged && git_status.is_none() {
        let mut to_check: Vec<String> = staged_in_domain
            .keys()
            .chain(staged_excluded_holders.keys())
            .chain(staged_docs.keys())
            .filter(|rel| !index_checked.contains_key(rel.as_str()))
            .cloned()
            .collect();
        to_check.sort();
        to_check.dedup();
        if !to_check.is_empty() {
            let refs: Vec<&Path> = to_check.iter().map(Path::new).collect();
            match repo.index_blob_oids(&refs) {
                Ok(oids) => {
                    for (rel, oid) in to_check.into_iter().zip(oids) {
                        let present = oid.is_some();
                        index_checked.insert(rel.clone(), present);
                        if !present {
                            let in_domain = domain.contains(Path::new(&rel));
                            if in_domain {
                                absent_in_index.insert(rel.clone());
                            }
                            if let Some(doc) = staged_in_domain.remove(&rel)
                                && !view::read_face::page_lock_items(&doc).is_empty()
                            {
                                unindexed_diverged.insert(rel.clone());
                            }
                            if let Some(doc) = staged_excluded_holders.remove(&rel)
                                && !view::read_face::page_lock_items(&doc).is_empty()
                            {
                                unindexed_diverged.insert(rel.clone());
                            }
                            if staged_docs.remove(&rel).is_some()
                                && in_domain
                                && ambient_targets.contains(&rel)
                            {
                                unindexed_diverged.insert(rel);
                            }
                        }
                    }
                }
                Err(other) => git_status = Some(Interval::CannotAsk(other.to_string())),
            }
        }
    }

    let unresolved: Vec<String> = ambient_targets
        .iter()
        .filter(|rel| {
            !worktree_docs.contains_key(rel.as_str())
                || (staged && !staged_docs.contains_key(rel.as_str()))
        })
        .cloned()
        .collect();
    if !unresolved.is_empty() {
        // The index names pages the worktree cannot show, and drops pages it
        // can, so its divergence takes part in the lookup.
        let mut index = if staged && git_status.is_none() {
            IndexSide::of(&repo, domain)
        } else {
            IndexSide::default()
        };
        let candidates = match resolution_candidates(root, domain, &unresolved, &mut index)? {
            Ok(candidates) => candidates,
            Err(reason) => {
                scoped_phase.stop();
                return Ok(ScopedOutcome::Fallback(reason));
            }
        };
        if let Some(fail) = index.failed {
            git_status = Some(Interval::CannotAsk(fail.to_string()));
        }
        for rel in &candidates {
            if let Some(bytes) = index.read.remove(rel) {
                div_map.entry(rel.clone()).or_insert(bytes);
            }
        }
        load_targets(
            root,
            domain,
            "",
            &candidates,
            &mut worktree_docs,
            &mut unserved,
        )?;
        overlay_targets(
            domain,
            &candidates,
            &div_map,
            &worktree_docs,
            &mut staged_docs,
        );
        if staged && git_status.is_none() {
            // Drop any candidate already known absent from the index so
            // `overlay_targets` cannot resurrect an evicted unindexed file.
            for rel in &candidates {
                if index_checked.get(rel.as_str()) == Some(&false) {
                    staged_docs.remove(rel);
                }
            }
            let mut new_candidates: Vec<String> = candidates
                .iter()
                .filter(|rel| {
                    staged_docs.contains_key(rel.as_str())
                        && !index_checked.contains_key(rel.as_str())
                })
                .cloned()
                .collect();
            new_candidates.sort();
            new_candidates.dedup();
            if !new_candidates.is_empty() {
                let refs: Vec<&Path> = new_candidates.iter().map(Path::new).collect();
                match repo.index_blob_oids(&refs) {
                    Ok(oids) => {
                        for (rel, oid) in new_candidates.into_iter().zip(oids) {
                            let present = oid.is_some();
                            index_checked.insert(rel.clone(), present);
                            if !present {
                                if domain.contains(Path::new(&rel)) {
                                    absent_in_index.insert(rel.clone());
                                }
                                if staged_docs.remove(&rel).is_some() {
                                    unindexed_diverged.insert(rel);
                                }
                            }
                        }
                    }
                    Err(other) => git_status = Some(Interval::CannotAsk(other.to_string())),
                }
            }
            // If a path-matching candidate suppressed alias lookup in
            // `resolution_candidates` and none survived as a served page in
            // `staged_docs` (evicted as unindexed, skipped as non-UTF-8, or
            // absent), run alias lookup now for that key.
            if git_status.is_none() {
                let mut alias_fallback_keys = BTreeSet::new();
                for rel in &unresolved {
                    let key = model::link_key(rel);
                    let had_path_match = candidates.iter().any(|cand| names_page(&key, cand));
                    let has_served_path_match = candidates.iter().any(|cand| {
                        names_page(&key, cand) && staged_docs.contains_key(cand.as_str())
                    });
                    if had_path_match && !has_served_path_match {
                        alias_fallback_keys.insert(key);
                    }
                }
                if !alias_fallback_keys.is_empty() {
                    let mut names = PageNames {
                        root,
                        domain,
                        walked: None,
                    };
                    let declaring = names.declaring_aliases()?;
                    let mut aliased: BTreeSet<String> =
                        pages_with_alias(&root.0, &declaring, &alias_fallback_keys)
                            .map_err(|e| Fail::tool(format!("cannot read the corpus: {e}")))?
                            .into_iter()
                            .collect();
                    // Also scan diverged staged blobs so aliases declared only
                    // in the git index (or deleted unstaged on disk) are found.
                    let mut staged_alias_side = IndexSide::of(&repo, domain);
                    let all_index_names: Vec<String> =
                        staged_alias_side.names.iter().cloned().collect();
                    staged_alias_side.load(&all_index_names);
                    if let Some(fail) = staged_alias_side.failed {
                        git_status = Some(Interval::CannotAsk(fail.to_string()));
                    } else {
                        for (rel, bytes) in &staged_alias_side.read {
                            if let Some(bytes) = bytes
                                && declares_alias(bytes.as_slice(), &alias_fallback_keys)
                                    .unwrap_or(false)
                            {
                                aliased.insert(rel.clone());
                                div_map.entry(rel.clone()).or_insert(Some(bytes.clone()));
                            }
                        }
                    }
                    if git_status.is_none() && !aliased.is_empty() {
                        let aliased_list: Vec<String> = aliased.into_iter().collect();
                        let refs: Vec<&Path> = aliased_list.iter().map(Path::new).collect();
                        match repo.index_blob_oids(&refs) {
                            Ok(oids) => {
                                let mut indexed_list: Vec<String> = Vec::new();
                                let mut indexed_oids: Vec<String> = Vec::new();
                                for (rel, oid) in aliased_list.into_iter().zip(oids) {
                                    index_checked.insert(rel.clone(), oid.is_some());
                                    if let Some(oid) = oid
                                        && domain.contains(Path::new(&rel))
                                    {
                                        indexed_list.push(rel);
                                        indexed_oids.push(oid);
                                    }
                                }
                                if !indexed_list.is_empty() {
                                    let oid_refs: Vec<&str> =
                                        indexed_oids.iter().map(String::as_str).collect();
                                    match repo.blobs_at(&oid_refs) {
                                        Ok(blobs) => {
                                            for (rel, blob) in indexed_list.into_iter().zip(blobs) {
                                                let Some(bytes) = blob else {
                                                    git_status = Some(Interval::CannotAsk(
                                                        format!(
                                                            "staged alias target `{rel}` blob is absent from the object store"
                                                        ),
                                                    ));
                                                    break;
                                                };
                                                parse_scoped_doc(
                                                    &rel,
                                                    bytes,
                                                    &mut staged_docs,
                                                    &mut unserved,
                                                );
                                            }
                                        }
                                        Err(other) => {
                                            git_status =
                                                Some(Interval::CannotAsk(other.to_string()));
                                        }
                                    }
                                }
                            }
                            Err(other) => git_status = Some(Interval::CannotAsk(other.to_string())),
                        }
                    }
                }
            }
        }
    }

    let mut diverged_paths: Vec<String> = div_map
        .keys()
        .filter(|rel| {
            domain.contains(Path::new(rel))
                || ambient_targets.contains(rel.as_str())
                || excluded_holders
                    .get(rel.as_str())
                    .is_some_and(|d| !view::read_face::page_lock_items(d).is_empty())
                || staged_excluded_holders
                    .get(rel.as_str())
                    .is_some_and(|d| !view::read_face::page_lock_items(d).is_empty())
        })
        .cloned()
        .chain(unindexed_diverged)
        .collect();
    diverged_paths.sort();
    diverged_paths.dedup();
    let mut interval = if staged {
        match git_status {
            Some(settled) => settled,
            None if diverged_paths.is_empty() => Interval::Coincides,
            None => Interval::Diverges(StagedBytes {
                paths: diverged_paths.clone(),
                files: fs::DomainFiles::default(),
                removed: BTreeSet::new(),
                present_extra: BTreeSet::new(),
                excluded_divergence: Vec::new(),
            }),
        }
    } else {
        Interval::NotAsked
    };

    crate::voice_excluded_note(&declined_holders);
    crate::voice_unserved(&unserved);

    let mut mounted_docs: BTreeMap<addr::MountName, model::Docs> = BTreeMap::new();
    let mut mounted_stores: BTreeMap<addr::MountName, PathBuf> = BTreeMap::new();
    for (name, targets) in &mounted_targets {
        let mount_root = &bound_roots[name];
        mounted_stores.insert(name.clone(), mount_root.clone());
        let mut mount_unserved = BTreeMap::new();
        // What this lane cannot read of a mounted root is the whole check's to
        // report, as a pin it cannot see.
        let docs = match mounted_target_docs(name, mount_root, targets, &mut mount_unserved) {
            Ok(docs) => docs,
            Err(reason) => {
                scoped_phase.stop();
                return Ok(ScopedOutcome::Fallback(reason));
            }
        };
        crate::voice_unserved(&mount_unserved);
        mounted_docs.insert(name.clone(), docs);
    }

    let rows_for = |docs: &model::Docs,
                    holders: &model::Docs,
                    excluded: &model::Docs,
                    disk: &dyn model::AmbientDisk| {
        let mut corpus = model::RootedCorpus::ambient(docs)
            .with_hash_domain(domain)
            .with_ambient_disk(disk);
        for (name, mdocs) in &mounted_docs {
            corpus = corpus.with_root(name.clone(), mdocs);
        }
        let colouring = timing::phase("check.pins");
        let colors = view::walk::lock_pin_colors_for_holders(
            &corpus,
            &mount_set,
            holders
                .iter()
                .chain(excluded.iter())
                .map(|(p, d)| (p.as_str(), d.as_ref())),
        );
        colouring.stop();
        crate::pins_lane::rows(colors)
    };

    let worktree_rows = rows_for(&worktree_docs, &worktree_in_domain, &excluded_holders, root);
    let mut foreign_cache = check::ForeignAnchoringCache::default();
    let worktree = assess_rows(
        root,
        domain,
        &worktree_rows,
        &mounted_stores,
        paths,
        check::LiveSource::Worktree,
        Some(&mut foreign_cache),
    )?;
    let staged = match &interval {
        Interval::Diverges(_) => {
            let staged_disk = StagedAmbientDisk {
                worktree: root,
                absent_in_index: &absent_in_index,
                present_in_index: &staged_docs,
                present_in_index_extra: &present_in_index_extra,
            };
            Some(Assessed {
                paths: diverged_paths,
                report: assess_rows(
                    root,
                    domain,
                    &rows_for(
                        &staged_docs,
                        &staged_in_domain,
                        &staged_excluded_holders,
                        &staged_disk,
                    ),
                    &mounted_stores,
                    paths,
                    check::LiveSource::Index,
                    Some(&mut foreign_cache),
                )?
                .report,
            })
        }
        Interval::Coincides => reconcile_coinciding_staged(
            root,
            domain,
            &worktree_rows,
            &mounted_stores,
            paths,
            &mut interval,
            &worktree,
            &mut foreign_cache,
        )?,
        _ => None,
    };
    scoped_phase.stop();
    Ok(ScopedOutcome::Built(Box::new(Built {
        interval,
        worktree,
        staged,
        armed: None,
    })))
}

fn is_md_path(rel: &str) -> bool {
    Path::new(rel)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// The pages of the mounted root `name` that `targets` can name, or the reason
/// to leave the bounded lane.
fn mounted_target_docs(
    name: &addr::MountName,
    root: &Path,
    targets: &BTreeSet<String>,
    unserved: &mut BTreeMap<String, String>,
) -> Result<model::Docs, String> {
    let root = fs::WorkspaceRoot(root.to_path_buf());
    let Ok(domain) = fs::domain::Domain::load(&root) else {
        return Err(format!("cannot read domain for mounted root `{name}`"));
    };
    let label = format!("{name}:");
    let in_root = |fail: Fail| format!("mounted root `{name}`: {}", fail.message);
    let mut docs = model::Docs::new();
    load_targets(&root, &domain, &label, targets, &mut docs, unserved).map_err(in_root)?;
    let unresolved: Vec<String> = targets
        .iter()
        .filter(|rel| !docs.contains_key(rel.as_str()))
        .cloned()
        .collect();
    if !unresolved.is_empty() {
        let candidates =
            resolution_candidates(&root, &domain, &unresolved, &mut IndexSide::default())
                .map_err(in_root)?
                .map_err(|reason| format!("{label} {reason}"))?;
        load_targets(&root, &domain, &label, &candidates, &mut docs, unserved).map_err(in_root)?;
    }
    Ok(docs)
}

/// Most pages one unresolved spelling may name before the bounded lane gives way.
const MAX_CANDIDATES_PER_TARGET: usize = 16;

/// Load into `docs` each of `targets` the corpus of `root` serves. `label`
/// prefixes a refusal's path (`root:` for a mounted root).
fn load_targets(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    label: &str,
    targets: &BTreeSet<String>,
    docs: &mut model::Docs,
    unserved: &mut BTreeMap<String, String>,
) -> Result<(), Fail> {
    for rel in targets {
        if docs.contains_key(rel)
            || !is_corpus_spelling(rel)
            || !domain.contains(Path::new(rel))
            || !is_walked_file(&root.0, rel)
        {
            continue;
        }
        match std::fs::read(root.0.join(rel)) {
            Ok(bytes) => parse_scoped_doc(rel, bytes, docs, unserved),
            Err(e) if is_absent(&e) => {}
            Err(e) => return Err(Fail::tool(format!("cannot read `{label}{rel}`: {e}"))),
        }
    }
    Ok(())
}

/// Lay `targets` into the staged interval's `docs`: the index's bytes where it
/// diverges, the worktree's page where it does not.
fn overlay_targets(
    domain: &fs::domain::Domain,
    targets: &BTreeSet<String>,
    divergence: &BTreeMap<String, Option<Vec<u8>>>,
    worktree_docs: &model::Docs,
    docs: &mut model::Docs,
) {
    for rel in targets {
        if !domain.contains(Path::new(rel)) {
            continue;
        }
        match divergence.get(rel) {
            Some(Some(bytes)) => {
                parse_scoped_doc(rel, bytes.clone(), docs, &mut BTreeMap::new());
            }
            Some(None) => {
                docs.remove(rel);
            }
            None => {
                if let Some(doc) = worktree_docs.get(rel)
                    && !docs.contains_key(rel)
                {
                    docs.insert(rel.clone(), std::sync::Arc::clone(doc));
                }
            }
        }
    }
}

/// Whether a corpus key can be spelled `rel`. The filesystem reads `./a`,
/// `a//b` and `a/../b` as other pages; no corpus holds a page by such a name.
fn is_corpus_spelling(rel: &str) -> bool {
    !rel.split('/').any(|seg| matches!(seg, "" | "." | ".."))
}

/// Where the git index differs from the worktree, read by name: the blobs come
/// only for the pages a lookup asks about. Empty where no index takes part.
#[derive(Default)]
struct IndexSide<'a> {
    repo: Option<&'a git::Repo>,
    names: BTreeSet<String>,
    /// What the index holds at the names asked so far; `None` where it drops
    /// the page.
    read: BTreeMap<String, Option<Vec<u8>>>,
    /// The first refusal: the staged interval could not be read.
    failed: Option<git::GitFail>,
}

impl<'a> IndexSide<'a> {
    fn of(repo: &'a git::Repo, domain: &fs::domain::Domain) -> Self {
        let mut side = IndexSide {
            repo: Some(repo),
            ..IndexSide::default()
        };
        match repo.staged_divergence_names() {
            Ok(names) => side.names.extend(
                names
                    .into_iter()
                    .filter(|rel| domain.contains(Path::new(rel))),
            ),
            Err(fail) => side.failed = Some(fail),
        }
        side
    }

    /// Read the diverged ones of `rels` not read yet.
    fn load<'r>(&mut self, rels: impl IntoIterator<Item = &'r String>) {
        let wanted: Vec<String> = rels
            .into_iter()
            .filter(|rel| self.names.contains(*rel) && !self.read.contains_key(*rel))
            .cloned()
            .collect();
        let Some(repo) = self.repo else { return };
        match repo.index_bytes(&wanted) {
            Ok(entries) => self.read.extend(entries),
            Err(fail) => {
                self.failed.get_or_insert(fail);
            }
        }
    }

    fn holds(&self, rel: &str) -> bool {
        matches!(self.read.get(rel), Some(Some(_)))
    }
}

/// The page names of one root, for a lookup: asked of a daemon that holds the
/// root ([`crate::pins_lane::held_pages`]), else listed once by the
/// hash-domain walk.
struct PageNames<'a> {
    root: &'a fs::WorkspaceRoot,
    domain: &'a fs::domain::Domain,
    walked: Option<Vec<String>>,
}

impl PageNames<'_> {
    /// At least every page [`names_page`] accepts for one of `keys`.
    fn naming(&mut self, keys: &BTreeSet<String>) -> Result<Vec<String>, Fail> {
        self.ask(names_query(keys))
    }

    /// At least every page whose frontmatter declares an alias.
    fn declaring_aliases(&mut self) -> Result<Vec<String>, Fail> {
        self.ask(
            "SELECT DISTINCT path FROM frontmatter WHERE key IN ('alias', 'aliases')".to_owned(),
        )
    }

    fn ask(&mut self, query: String) -> Result<Vec<String>, Fail> {
        // A walk means the daemon gave no answer; it is not asked again.
        if let Some(walked) = &self.walked {
            return Ok(walked.clone());
        }
        if let Some(pages) = crate::pins_lane::held_pages(&self.root.0, query) {
            return Ok(pages);
        }
        let walking = timing::phase("check.resolve.walk");
        let walked: Vec<String> = fs::hash_domain(self.root, self.domain)
            .map_err(|e| Fail::tool(format!("cannot read the corpus: {e}")))?
            .into_iter()
            .filter_map(|rel| rel.into_os_string().into_string().ok())
            .collect();
        walking.stop();
        self.walked = Some(walked.clone());
        Ok(walked)
    }
}

/// The `sql` question for the pages one of `keys` can name. It may answer more
/// than [`names_page`] accepts, never less: a character SQL could fold or read
/// otherwise than the resolver does becomes a wildcard.
fn names_query(keys: &BTreeSet<String>) -> String {
    let arms: Vec<String> = keys
        .iter()
        .map(|key| {
            let pattern: String = key
                .chars()
                .map(|c| {
                    let caseless =
                        c.is_alphanumeric() && c.to_lowercase().eq([c]) && c.to_uppercase().eq([c]);
                    if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '.' | ' ') || caseless {
                        c
                    } else {
                        '%'
                    }
                })
                .collect();
            format!("lower(path) LIKE '{pattern}.md%' OR lower(path) LIKE '%/{pattern}.md%'")
        })
        .collect();
    format!("SELECT path FROM doc WHERE {}", arms.join(" OR "))
}

/// Whether the resolver answers the link key `key` with the page at `path`, by
/// basename or by path tail.
fn names_page(key: &str, path: &str) -> bool {
    if key.contains('/') {
        model::matches_qualified_path(path, &format!("{key}.md"))
    } else {
        model::basename_lc(path) == key
    }
}

/// Every page of `root`, on disk or in the `index`, that
/// [`model::CorpusIndex`] could answer one of `targets` with: by basename, by
/// path tail, or by a frontmatter alias when no path matches. Over the holders
/// and these pages the resolver picks what it picks over the whole corpus. The
/// lookup reads names and frontmatter; it parses no body.
///
/// The inner error is the reason to leave the bounded lane.
fn resolution_candidates(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    targets: &[String],
    index: &mut IndexSide<'_>,
) -> Result<Result<BTreeSet<String>, String>, Fail> {
    resolution_candidates_inner(
        root,
        domain,
        targets,
        index,
        Some(MAX_CANDIDATES_PER_TARGET),
    )
}

/// Uncapped variant of [`resolution_candidates`] for full-corpus staged
/// reconciliation lanes, which must never turn >16 same-basename tracked pages
/// into `Interval::CannotAsk`.
fn resolution_candidates_uncapped(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    targets: &[String],
    index: &mut IndexSide<'_>,
) -> Result<BTreeSet<String>, Fail> {
    match resolution_candidates_inner(root, domain, targets, index, None)? {
        Ok(candidates) => Ok(candidates),
        Err(reason) => unreachable!("uncapped resolution_candidates returned cap error: {reason}"),
    }
}

fn resolution_candidates_inner(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    targets: &[String],
    index: &mut IndexSide<'_>,
    max_per_target: Option<usize>,
) -> Result<Result<BTreeSet<String>, String>, Fail> {
    let resolving = timing::phase("check.resolve");
    let keys: BTreeSet<String> = targets.iter().map(|rel| model::link_key(rel)).collect();
    let mut names = PageNames {
        root,
        domain,
        walked: None,
    };
    let on_disk = names.naming(&keys)?;

    let mut candidates = BTreeSet::new();
    let mut alias_keys = BTreeSet::new();
    for key in keys {
        let of_index: Vec<String> = index
            .names
            .iter()
            .filter(|path| names_page(&key, path))
            .cloned()
            .collect();
        index.load(&of_index);
        let mut matching: BTreeSet<String> = on_disk
            .iter()
            .filter(|path| names_page(&key, path))
            .cloned()
            .collect();
        // An alias answers only where no path does, and the two intervals may
        // differ on that.
        if matching.is_empty()
            || !(matching.iter().any(|path| !index.names.contains(path))
                || of_index.iter().any(|path| index.holds(path)))
        {
            alias_keys.insert(key.clone());
        }
        matching.extend(of_index.into_iter().filter(|path| index.holds(path)));
        if let Some(limit) = max_per_target
            && matching.len() > limit
        {
            return Ok(Err(format!(
                "ambiguous target `{key}` ({} matching pages)",
                matching.len()
            )));
        }
        candidates.extend(matching);
    }
    if !alias_keys.is_empty() {
        let mut aliased: BTreeSet<String> =
            pages_with_alias(&root.0, &names.declaring_aliases()?, &alias_keys)
                .map_err(|e| Fail::tool(format!("cannot read the corpus: {e}")))?
                .into_iter()
                .collect();
        index.load(&index.names.clone());
        for (rel, bytes) in &index.read {
            if let Some(bytes) = bytes
                && declares_alias(bytes.as_slice(), &alias_keys).unwrap_or(false)
            {
                aliased.insert(rel.clone());
            }
        }
        if let Some(limit) = max_per_target
            && aliased.len() > limit * alias_keys.len()
        {
            return Ok(Err(format!(
                "ambiguous alias ({} matching pages)",
                aliased.len()
            )));
        }
        candidates.extend(aliased);
    }
    index.load(&candidates);
    resolving.stop();
    Ok(Ok(candidates))
}

/// The pages of `rels` whose frontmatter declares an alias in `keys`.
fn pages_with_alias(
    root: &Path,
    rels: &[String],
    keys: &BTreeSet<String>,
) -> std::io::Result<Vec<String>> {
    const MAX_READERS: usize = 8;
    let scan = |part: &[String]| -> std::io::Result<Vec<String>> {
        let mut found = Vec::new();
        for rel in part {
            let declares = std::fs::File::open(root.join(rel))
                .and_then(|file| declares_alias(std::io::BufReader::new(file), keys));
            match declares {
                Ok(true) => found.push(rel.clone()),
                Ok(false) => {}
                Err(e) if is_absent(&e) => {}
                Err(e) => return Err(std::io::Error::new(e.kind(), format!("`{rel}`: {e}"))),
            }
        }
        Ok(found)
    };
    let readers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_READERS);
    let part = rels.len().div_ceil(readers).max(1);
    let scan = &scan;
    std::thread::scope(|scope| {
        let workers: Vec<_> = rels
            .chunks(part)
            .map(|part| scope.spawn(move || scan(part)))
            .collect();
        let mut found = Vec::new();
        for worker in workers {
            found.extend(worker.join().expect("the alias scan does not panic")?);
        }
        Ok(found)
    })
}

/// Whether the page's frontmatter declares an alias in `keys`. Reads no
/// further than the closing fence; [`model::doc_aliases`] reads the block.
fn declares_alias(
    mut page: impl std::io::BufRead,
    keys: &BTreeSet<String>,
) -> std::io::Result<bool> {
    let mut head = Vec::new();
    let mut names_alias = false;
    loop {
        let start = head.len();
        if page.read_until(b'\n', &mut head)? == 0 {
            break;
        }
        let line = &head[start..];
        if start == 0 {
            if !line.starts_with(b"---") {
                return Ok(false);
            }
        } else if line.trim_ascii_end() == b"---" {
            break;
        }
        names_alias |= line.windows(5).any(|w| w == b"alias");
    }
    if !names_alias {
        return Ok(false);
    }
    let Ok(text) = String::from_utf8(head) else {
        return Ok(false);
    };
    let doc = model::build(text.clone(), syntax::parse(&text));
    Ok(model::doc_aliases(&doc)
        .iter()
        .any(|alias| keys.contains(alias)))
}

/// The path names nothing: it is gone, or one of its directories is now a file.
fn is_absent(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Whether any component of `rel` below `root` is a symlink. The corpus walk
/// enters none, so a file reached through one is not a member.
fn through_symlink(root: &Path, rel: &str) -> bool {
    let mut at = root.to_path_buf();
    Path::new(rel).components().any(|component| {
        at.push(component);
        std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

/// Whether the corpus walk of `root` would meet a file at `rel`.
fn is_walked_file(root: &Path, rel: &str) -> bool {
    root.join(rel).is_file() && !through_symlink(root, rel)
}

/// Whether the hash-domain walk leaves out `rel` and everything beneath it: a
/// dot segment, or a directory the ignore list prunes. The whole check skips
/// what it cannot read there and refuses anywhere else.
fn outside_domain_walk(domain: &fs::domain::Domain, rel: &Path) -> bool {
    rel.ancestors().any(|at| {
        at.file_name()
            .is_some_and(|name| fs::domain::dot_segment(&name.to_string_lossy()))
            || domain.prunes_dir(at)
    })
}

fn collect_md_under(
    root: &Path,
    domain: &fs::domain::Domain,
    rel: &str,
    out: &mut BTreeSet<String>,
) -> Result<(), Fail> {
    let full = root.join(rel);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(e) if is_absent(&e) || outside_domain_walk(domain, Path::new(rel)) => return Ok(()),
        Err(e) => {
            return Err(Fail::tool(format!("cannot inspect `{rel}`: {e}")));
        }
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_file() {
        if is_md_path(rel) {
            out.insert(rel.to_owned());
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let mut stack = vec![full];
    while let Some(dir) = stack.pop() {
        let skips_unreadable = dir
            .strip_prefix(root)
            .is_ok_and(|rel| outside_domain_walk(domain, rel));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if skips_unreadable => continue,
            Err(e) => {
                return Err(Fail::tool(format!(
                    "cannot read directory {}: {e}",
                    dir.display()
                )));
            }
        };
        for entry in entries {
            let (entry, ft) = match entry.and_then(|e| e.file_type().map(|ft| (e, ft))) {
                Ok(read) => read,
                Err(_) if skips_unreadable => continue,
                Err(e) => {
                    return Err(Fail::tool(format!(
                        "cannot read directory {}: {e}",
                        dir.display()
                    )));
                }
            };
            let path = entry.path();
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && let Ok(stripped) = path.strip_prefix(root)
                && let Some(text) = stripped.to_str()
                && is_md_path(text)
            {
                out.insert(text.to_owned());
            }
        }
    }
    Ok(())
}

fn parse_scoped_doc(
    rel: &str,
    bytes: Vec<u8>,
    docs: &mut model::Docs,
    unserved: &mut BTreeMap<String, String>,
) {
    if let Ok(text) = String::from_utf8(bytes) {
        let doc = model::build(text.clone(), syntax::parse(&text));
        docs.insert(rel.to_owned(), std::sync::Arc::new(doc));
    } else {
        docs.remove(rel);
        unserved.insert(rel.to_owned(), "is not valid UTF-8".to_owned());
    }
}

/// Bind `MERIDIAN.md`'s mount table into `(MountSet, bound_roots)` without
/// reading or parsing any mounted root's corpus.
fn bind_mount_table_headers() -> (addr::MountSet, BTreeMap<addr::MountName, PathBuf>) {
    let env = config::Env::from_process();
    let Ok(resolution) = config::resolve(&env) else {
        return (addr::MountSet::default(), BTreeMap::new());
    };
    let Ok(table) = resolution.bind(&env) else {
        return (addr::MountSet::default(), BTreeMap::new());
    };
    let mut bound = Vec::new();
    let mut unreachable = Vec::new();
    let mut roots = BTreeMap::new();
    for mount in table.mounts() {
        let Ok(name) = addr::MountName::parse(mount.name()) else {
            continue;
        };
        if mount.state().refuses() {
            let detail = match mount.state() {
                config::mount::MountState::PathUnseeable { detail } => detail.clone(),
                other => other.detail(),
            };
            unreachable.push((name, mount.declared_path().to_owned(), detail));
            continue;
        }
        let Some(path) = mount.canonical_path() else {
            continue;
        };
        bound.push(name.clone());
        roots.insert(name, path.to_path_buf());
    }
    let mut set = addr::MountSet::new(bound);
    for (name, path, detail) in unreachable {
        set = set.with_unreachable(name, path, detail);
    }
    (set, roots)
}

/// The in-process lane: one read of the worktree, whose bytes feed the fold, the
/// corpus, every interval's pin rows and the armed queries.
#[allow(clippy::too_many_lines)] // linear worktree + staged + armed assembly over one snapshot
fn assess_in_process(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    probe: StagedProbe,
    paths: &[String],
    prepared_armed: Option<crate::check_armed::Prepared>,
) -> Result<Built, Fail> {
    crate::build_gate::enter();
    // The same walk lists the markdown the domain does NOT carry: the note
    // below and the out-of-domain pin holders both read that one list.
    let (worktree_files, worktree_fold, outside) = fs::domain_snapshot_with_excluded(root)
        .map_err(|e| Fail::tool(format!("cannot read the corpus: {e}")))?;
    let mut interval = staged_interval(probe, domain, &worktree_files);

    // The corpora are built before the mount table, because they say which roots the
    // table must build; each interval's corpus is built exactly once.
    let worktree_docs = build_corpus(worktree_files);
    // `check` assesses every pin the corpus carries — a population the caller
    // did not name — so it owes the enumerator clause (§12.1): it may exclude
    // what its attestation cannot reach, never SILENTLY. Voiced once, for the
    // worktree interval: the excluded population is domain-derived, and both
    // intervals stand under the same domain.
    crate::voice_excluded_listed(&outside, &worktree_docs);
    let mut staged_docs = match &interval {
        Interval::Diverges(bytes) => Some(build_corpus(bytes.files.clone())),
        _ => None,
    };

    // The pins the workspace DECLARES outside the hash domain. For the staged
    // interval, overlay staged additions/modifications/removals from the index
    // so a staged edit on a tracked out-of-domain pin holder is assessed at its
    // index bytes.
    let excluded = excluded_holders(root, &outside);
    let staged_excluded_base = match &interval {
        Interval::Diverges(bytes) => {
            let mut docs = excluded.clone();
            for (rel, opt_bytes) in &bytes.excluded_divergence {
                match opt_bytes {
                    Some(raw) => {
                        if let Ok(text) = String::from_utf8(raw.clone()) {
                            let doc = model::build(text.clone(), syntax::parse(&text));
                            docs.insert(rel.clone(), std::sync::Arc::new(doc));
                        } else {
                            docs.remove(rel);
                        }
                    }
                    None => {
                        docs.remove(rel);
                    }
                }
            }
            docs
        }
        _ => model::Docs::new(),
    };

    // The real mount table, through the one loader `mrd walk` uses. The table is whole;
    // only the corpora narrow, to the roots this check's own lock addresses name.
    let mut needed = crate::walk_cmd::lock_addressed_roots(&worktree_docs);
    needed.append(&mut crate::walk_cmd::lock_addressed_roots(&excluded));
    if let Some(docs) = &staged_docs {
        needed.append(&mut crate::walk_cmd::lock_addressed_roots(docs));
    }
    needed.append(&mut crate::walk_cmd::lock_addressed_roots(
        &staged_excluded_base,
    ));
    let mounts = crate::walk_cmd::load_mounts_for(&needed);
    // D-F: each MOUNTED root's store answers durability for the form-3 rows
    // that name it — the map is the loaded corpora's own (name, bound path)
    // pairs, so the store asked is the tree the row was coloured against.
    let mounted: BTreeMap<addr::MountName, PathBuf> = mounts
        .corpora
        .iter()
        .map(|m| (m.name.clone(), m.root.clone()))
        .collect();

    // One interval's rows: coloured through the one computer with the real mount
    // table.
    let rows_of = |docs: &model::Docs,
                   extra_holders: &model::Docs,
                   disk: &dyn model::AmbientDisk| {
        let corpus = mounts.rooted(docs, domain, root).with_ambient_disk(disk);
        let colouring = timing::phase("check.pins");
        let colors =
            view::walk::lock_pin_colors_rooted_with_sources(&corpus, mounts.set(), extra_holders);
        colouring.stop();
        crate::pins_lane::rows(colors)
    };
    let worktree_rows = rows_of(&worktree_docs, &excluded, root);
    let mut foreign_cache = check::ForeignAnchoringCache::default();
    let worktree = assess_rows(
        root,
        domain,
        &worktree_rows,
        &mounted,
        paths,
        check::LiveSource::Worktree,
        Some(&mut foreign_cache),
    )?;
    let staged = match (&mut interval, &mut staged_docs) {
        (Interval::Diverges(bytes), Some(docs)) => {
            match filter_staged_corpus_against_index(
                root,
                domain,
                &mounts,
                docs,
                &staged_excluded_base,
                paths,
                &mut bytes.removed,
            ) {
                Ok((staged_excluded, extra_diverged)) => {
                    if !extra_diverged.is_empty() {
                        bytes.paths.extend(extra_diverged);
                        bytes.paths.sort();
                        bytes.paths.dedup();
                    }
                    let staged_disk = StagedAmbientDisk {
                        worktree: root,
                        absent_in_index: &bytes.removed,
                        present_in_index: docs,
                        present_in_index_extra: &bytes.present_extra,
                    };
                    Some(Assessed {
                        paths: bytes.paths.clone(),
                        report: assess_rows(
                            root,
                            domain,
                            &rows_of(docs, &staged_excluded, &staged_disk),
                            &mounted,
                            paths,
                            check::LiveSource::Index,
                            Some(&mut foreign_cache),
                        )?
                        .report,
                    })
                }
                Err(fail) => {
                    interval = Interval::CannotAsk(fail.to_string());
                    None
                }
            }
        }
        (Interval::Coincides, _) => reconcile_coinciding_staged(
            root,
            domain,
            &worktree_rows,
            &mounted,
            paths,
            &mut interval,
            &worktree,
            &mut foreign_cache,
        )?,
        _ => None,
    };
    // The armed plane over the worktree snapshot.
    let armed = prepared_armed.map(|prepared| match prepared {
        crate::check_armed::Prepared::Settled(plane) => plane,
        crate::check_armed::Prepared::NeedsQueries(pending) => {
            pending.eval_in_process(root, &worktree_docs, domain, &worktree_fold.0)
        }
    });
    Ok(Built {
        interval,
        worktree,
        staged,
        armed,
    })
}

/// Resolved in-domain ambient targets currently present in `staged_docs` for
/// `holders`. Builds only an ambient `CorpusIndex` (never re-indexing mounted
/// roots).
fn resolved_staged_targets(
    domain: &fs::domain::Domain,
    mounts: &addr::MountSet,
    staged_docs: &model::Docs,
    extra_holders: &model::Docs,
    holders: &[String],
) -> BTreeSet<String> {
    let corpus = model::RootedCorpus::ambient(staged_docs).with_hash_domain(domain);
    let index = view::read_face::corpus_index(staged_docs);
    let mut targets = BTreeSet::new();
    for holder in holders {
        let Some(doc) = staged_docs
            .get(holder)
            .or_else(|| extra_holders.get(holder))
        else {
            continue;
        };
        for item in
            view::read_face::page_lock_items_in_rooted_corpus(holder, doc, &index, &corpus, mounts)
        {
            if item.lock_refusal.is_none()
                && item.to_root.is_none()
                && item.root_refusal.is_none()
                && staged_docs.contains_key(&item.to_path)
            {
                targets.insert(item.to_path);
            }
        }
    }
    targets
}

/// Remove lock-holding pages and their resolved in-domain ambient targets that
/// are absent from the active `GIT_INDEX_FILE` from `staged_docs` (and return
/// the indexed subset of `excluded` plus any newly discovered diverged paths).
///
/// Queries git ONLY for actual lock holders under `paths` and their resolved
/// ambient targets, never enumerating unrelated untracked files across a large
/// multi-agent tree.
fn filter_staged_corpus_against_index(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    mounts: &crate::walk_cmd::Mounts,
    staged_docs: &mut model::Docs,
    excluded: &model::Docs,
    paths: &[String],
    absent_in_index: &mut BTreeSet<String>,
) -> Result<(model::Docs, Vec<String>), git::GitFail> {
    let mut staged_excluded = excluded.clone();
    let mut candidate_holders: Vec<String> = staged_docs
        .iter()
        .chain(excluded.iter())
        .filter(|(rel, doc)| {
            crate::check_armed::under(paths, rel)
                && !view::read_face::page_lock_items(doc).is_empty()
        })
        .map(|(rel, _)| rel.clone())
        .collect();
    candidate_holders.sort();
    candidate_holders.dedup();
    if candidate_holders.is_empty() {
        return Ok((staged_excluded, Vec::new()));
    }

    let repo = git::Repo::at(&root.0);
    let mut index_checked: BTreeMap<String, bool> = BTreeMap::new();
    let mut extra_diverged: Vec<String> = Vec::new();

    // Batch holders + their initial resolved ambient targets into ONE git call.
    let mut initial_batch: BTreeSet<String> = candidate_holders.iter().cloned().collect();
    initial_batch.extend(resolved_staged_targets(
        domain,
        mounts.set(),
        staged_docs,
        excluded,
        &candidate_holders,
    ));

    let batch_list: Vec<String> = initial_batch.into_iter().collect();
    let batch_refs: Vec<&Path> = batch_list.iter().map(Path::new).collect();
    let oids = repo.index_blob_oids(&batch_refs)?;
    for (rel, oid) in batch_list.into_iter().zip(oids) {
        index_checked.insert(rel, oid.is_some());
    }

    let mut indexed_holders: Vec<String> = Vec::new();
    for holder in candidate_holders {
        if index_checked.get(&holder).copied().unwrap_or(false) {
            indexed_holders.push(holder);
        } else {
            if domain.contains(Path::new(&holder)) {
                absent_in_index.insert(holder.clone());
            }
            staged_docs.remove(&holder);
            staged_excluded.remove(&holder);
            extra_diverged.push(holder);
        }
    }

    // Remove any unindexed in-domain targets resolved by indexed holders. If
    // removing an untracked basename/alias decoy reveals another candidate in
    // `staged_docs`, repeat until fixed point (each pass removes >= 1 doc).
    loop {
        let resolved_targets = resolved_staged_targets(
            domain,
            mounts.set(),
            staged_docs,
            &staged_excluded,
            &indexed_holders,
        );
        let to_check: Vec<String> = resolved_targets
            .iter()
            .filter(|rel| !index_checked.contains_key(rel.as_str()))
            .cloned()
            .collect();
        if !to_check.is_empty() {
            let refs: Vec<&Path> = to_check.iter().map(Path::new).collect();
            let oids = repo.index_blob_oids(&refs)?;
            for (rel, oid) in to_check.into_iter().zip(oids) {
                index_checked.insert(rel, oid.is_some());
            }
        }
        let mut removed_any = false;
        for target in resolved_targets {
            if !index_checked.get(&target).copied().unwrap_or(false) {
                if domain.contains(Path::new(&target)) {
                    absent_in_index.insert(target.clone());
                }
                if staged_docs.remove(&target).is_some() {
                    extra_diverged.push(target);
                    removed_any = true;
                }
            }
        }
        if !removed_any {
            break;
        }
    }

    extra_diverged.sort();
    extra_diverged.dedup();
    Ok((staged_excluded, extra_diverged))
}

fn orphan_key(o: &check::OrphanedBlob) -> (&str, &str, &str) {
    (o.src_path.as_str(), o.key.as_str(), o.blob_sha.as_str())
}

/// Load in-domain indexed pages directly from their stage-0 git blob OIDs in
/// `index_map`, failing closed on missing OIDs, missing blobs, git errors, or
/// non-UTF-8 content.
fn load_indexed_docs_from_blobs(
    domain: &fs::domain::Domain,
    repo: &git::Repo,
    targets: &BTreeSet<String>,
    index_map: &BTreeMap<String, Option<String>>,
    docs: &mut model::Docs,
) -> Result<(), String> {
    let mut to_load: Vec<(&str, &str)> = Vec::new();
    for rel in targets {
        if docs.contains_key(rel.as_str())
            || !is_corpus_spelling(rel)
            || !domain.contains(Path::new(rel))
        {
            continue;
        }
        let Some(oid) = index_map.get(rel).and_then(Option::as_deref) else {
            return Err(format!(
                "indexed target `{rel}` has no stage-0 blob oid while re-colouring staged pins"
            ));
        };
        to_load.push((rel.as_str(), oid));
    }
    if to_load.is_empty() {
        return Ok(());
    }
    let oids: Vec<&str> = to_load.iter().map(|(_, oid)| *oid).collect();
    let blobs = repo
        .blobs_at(&oids)
        .map_err(|fail| format!("the object store could not read staged target blobs: {fail}"))?;
    for ((rel, _), blob) in to_load.into_iter().zip(blobs) {
        let Some(bytes) = blob else {
            return Err(format!(
                "staged target `{rel}` blob is absent from the object store"
            ));
        };
        let Ok(text) = String::from_utf8(bytes) else {
            // Match `fs::build_corpus` and `parse_scoped_doc`: non-UTF-8
            // markdown files are omitted from the corpus as unserved rather
            // than failing the interval closed.
            continue;
        };
        docs.insert(
            rel.to_owned(),
            std::sync::Arc::new(model::build(text.clone(), syntax::parse(&text))),
        );
    }
    Ok(())
}

/// Re-resolve and re-colour the ambient pins of `holders` against ONLY the
/// indexed target pages (excluding every path absent from the active
/// `GIT_INDEX_FILE`), so untracked decoys neither mask drifted tracked targets
/// nor falsely shadow clean tracked fallbacks or case-mismatched APFS paths.
///
/// Returns `Ok(Err(detail))` when candidate lookup fails closed (`>16` matches
/// or git error) so callers turn that into `Interval::CannotAsk(detail)`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn recolor_indexed_holders_ambient(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    repo: &git::Repo,
    holders: &BTreeSet<String>,
    index_map: &mut BTreeMap<String, Option<String>>,
    absent_in_index: &mut BTreeSet<String>,
    present_in_index_extra: &BTreeSet<String>,
    unindexed_targets: &mut BTreeSet<String>,
) -> Result<Result<BTreeMap<String, Vec<wire::PinRow>>, String>, Fail> {
    // Read each indexed holder directly from its staged git blob OID so a
    // concurrent worktree deletion/edit never drops its pins (and fail closed
    // on missing blobs or non-UTF-8 holders).
    let holder_list: Vec<String> = holders.iter().cloned().collect();
    let mut holder_oids: Vec<&str> = Vec::with_capacity(holder_list.len());
    for rel in &holder_list {
        let Some(oid) = index_map.get(rel).and_then(Option::as_deref) else {
            return Ok(Err(format!(
                "indexed holder `{rel}` has no stage-0 blob oid while re-colouring staged pins"
            )));
        };
        holder_oids.push(oid);
    }
    let blobs = match repo.blobs_at(&holder_oids) {
        Ok(blobs) => blobs,
        Err(fail) => {
            return Ok(Err(format!(
                "the object store could not read staged holder blobs: {fail}"
            )));
        }
    };
    let mut holder_in_domain = model::Docs::new();
    let mut holder_excluded = model::Docs::new();
    for (rel, blob) in holder_list.into_iter().zip(blobs) {
        let Some(bytes) = blob else {
            return Ok(Err(format!(
                "staged holder `{rel}` blob is absent from the object store"
            )));
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(Err(format!(
                "staged holder `{rel}` is not valid UTF-8 in the git index"
            )));
        };
        let doc = std::sync::Arc::new(model::build(text.clone(), syntax::parse(&text)));
        if domain.contains(Path::new(&rel)) {
            holder_in_domain.insert(rel, doc);
        } else {
            holder_excluded.insert(rel, doc);
        }
    }

    let mut ambient_targets: BTreeSet<String> = BTreeSet::new();
    for doc in holder_in_domain.values().chain(holder_excluded.values()) {
        for item in view::read_face::page_lock_items(doc) {
            if item.lock_refusal.is_some() {
                continue;
            }
            if let Ok(parsed) = addr::Addr::parse(&item.to_path)
                && parsed.root().is_none()
            {
                ambient_targets.insert(item.to_path);
            }
        }
    }

    // Load exact indexed ambient targets directly from their stage-0 git blobs
    // (querying any exact in-domain spellings not yet in `index_map`), then
    // resolve any remaining spellings (including unindexed exact targets that
    // might have a tracked fallback, or case-mismatched paths on APFS) against
    // disk candidates uncapped and keep ONLY the indexed ones (also read from
    // their stage-0 git blobs).
    let mut target_docs = holder_in_domain.clone();
    let unchecked_exact: Vec<String> = ambient_targets
        .iter()
        .filter(|rel| {
            is_corpus_spelling(rel)
                && is_md_path(rel)
                && domain.contains(Path::new(rel))
                && !index_map.contains_key(rel.as_str())
        })
        .cloned()
        .collect();
    if !unchecked_exact.is_empty() {
        let refs: Vec<&Path> = unchecked_exact.iter().map(Path::new).collect();
        let oids = match repo.index_blob_oids(&refs) {
            Ok(oids) => oids,
            Err(fail) => {
                return Ok(Err(format!("the object store could not be asked: {fail}")));
            }
        };
        for (rel, oid) in unchecked_exact.into_iter().zip(oids) {
            index_map.insert(rel, oid);
        }
    }
    let exact_indexed: BTreeSet<String> = ambient_targets
        .iter()
        .filter(|rel| {
            index_map
                .get(rel.as_str())
                .and_then(Option::as_deref)
                .is_some()
        })
        .cloned()
        .collect();
    if let Err(detail) =
        load_indexed_docs_from_blobs(domain, repo, &exact_indexed, index_map, &mut target_docs)
    {
        return Ok(Err(detail));
    }

    let need_resolve: Vec<String> = ambient_targets
        .iter()
        .filter(|rel| !target_docs.contains_key(rel.as_str()))
        .cloned()
        .collect();
    if !need_resolve.is_empty() {
        let candidates =
            resolution_candidates_uncapped(root, domain, &need_resolve, &mut IndexSide::default())?;
        let to_check: Vec<String> = candidates
            .iter()
            .filter(|rel| !index_map.contains_key(rel.as_str()))
            .cloned()
            .collect();
        if !to_check.is_empty() {
            let refs: Vec<&Path> = to_check.iter().map(Path::new).collect();
            let oids = match repo.index_blob_oids(&refs) {
                Ok(oids) => oids,
                Err(fail) => {
                    return Ok(Err(format!("the object store could not be asked: {fail}")));
                }
            };
            for (rel, oid) in to_check.into_iter().zip(oids) {
                index_map.insert(rel, oid);
            }
        }
        let mut indexed_candidates = BTreeSet::new();
        for rel in &candidates {
            if index_map.get(rel).and_then(Option::as_deref).is_some() {
                indexed_candidates.insert(rel.clone());
            } else if domain.contains(Path::new(rel)) {
                absent_in_index.insert(rel.clone());
                unindexed_targets.insert(rel.clone());
            }
        }
        if let Err(detail) = load_indexed_docs_from_blobs(
            domain,
            repo,
            &indexed_candidates,
            index_map,
            &mut target_docs,
        ) {
            return Ok(Err(detail));
        }
        // If a path-matching candidate suppressed alias lookup in
        // `resolution_candidates_uncapped` and none survived as a served page
        // in `target_docs` (evicted as unindexed or skipped as non-UTF-8), run
        // alias lookup for that key.
        let mut alias_fallback_keys = BTreeSet::new();
        for rel in &need_resolve {
            let key = model::link_key(rel);
            let had_path_match = candidates.iter().any(|cand| names_page(&key, cand));
            let has_served_path_match = candidates
                .iter()
                .any(|cand| names_page(&key, cand) && target_docs.contains_key(cand.as_str()));
            if had_path_match && !has_served_path_match {
                alias_fallback_keys.insert(key);
            }
        }
        if !alias_fallback_keys.is_empty() {
            let mut names = PageNames {
                root,
                domain,
                walked: None,
            };
            let declaring = names.declaring_aliases()?;
            let aliased = match pages_with_alias(&root.0, &declaring, &alias_fallback_keys) {
                Ok(aliased) => aliased,
                Err(err) => {
                    return Ok(Err(format!(
                        "cannot read alias frontmatter while re-colouring staged targets: {err}"
                    )));
                }
            };
            let alias_check: Vec<String> = aliased
                .iter()
                .filter(|rel| !index_map.contains_key(rel.as_str()))
                .cloned()
                .collect();
            if !alias_check.is_empty() {
                let refs: Vec<&Path> = alias_check.iter().map(Path::new).collect();
                let oids = match repo.index_blob_oids(&refs) {
                    Ok(oids) => oids,
                    Err(fail) => {
                        return Ok(Err(format!("the object store could not be asked: {fail}")));
                    }
                };
                for (rel, oid) in alias_check.into_iter().zip(oids) {
                    index_map.insert(rel, oid);
                }
            }
            let mut indexed_aliased = BTreeSet::new();
            for rel in aliased {
                if index_map.get(&rel).and_then(Option::as_deref).is_some() {
                    indexed_aliased.insert(rel);
                } else if domain.contains(Path::new(&rel)) {
                    absent_in_index.insert(rel.clone());
                    unindexed_targets.insert(rel);
                }
            }
            if let Err(detail) = load_indexed_docs_from_blobs(
                domain,
                repo,
                &indexed_aliased,
                index_map,
                &mut target_docs,
            ) {
                return Ok(Err(detail));
            }
        }
    }

    let (mount_set, _bound_roots) = bind_mount_table_headers();
    let staged_disk = StagedAmbientDisk {
        worktree: root,
        absent_in_index,
        present_in_index: &target_docs,
        present_in_index_extra,
    };
    let corpus = model::RootedCorpus::ambient(&target_docs)
        .with_hash_domain(domain)
        .with_ambient_disk(&staged_disk);
    let colors = view::walk::lock_pin_colors_for_holders(
        &corpus,
        &mount_set,
        holder_in_domain
            .iter()
            .chain(holder_excluded.iter())
            .map(|(p, d)| (p.as_str(), d.as_ref())),
    );
    let mut by_holder: BTreeMap<String, Vec<wire::PinRow>> = BTreeMap::new();
    for row in crate::pins_lane::rows(colors) {
        let is_foreign = row
            .object
            .as_deref()
            .and_then(|obj| addr::Addr::parse(obj).ok())
            .is_some_and(|parsed| parsed.root().is_some());
        if !is_foreign {
            by_holder.entry(row.holder.clone()).or_default().push(row);
        }
    }
    Ok(Ok(by_holder))
}

/// When `--staged` / `--commit-gate` observed `Interval::Coincides` (no tracked
/// in-domain path diverged), check scoped pin holders first and then indexed
/// holders' ambient targets against the active `GIT_INDEX_FILE`.
///
/// - Clean commits whose holders and targets are all in the index return
///   `Ok(None)` immediately with ZERO duplicate `ask_store` calls on ambient or
///   mounted foreign roots.
/// - Holders absent from the active `GIT_INDEX_FILE` (untracked WIP files or
///   newly staged files omitted from a partial-commit temporary index) are
///   excluded from the staged claim plane, `--require-pins` coverage, and
///   anchoring totals before any target resolution runs.
/// - Whenever any exact or non-exact target candidate of an indexed holder is
///   absent from the active `GIT_INDEX_FILE`, the affected indexed holders are
///   re-resolved and re-coloured against ONLY the indexed corpus.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn reconcile_coinciding_staged(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    rows: &[wire::PinRow],
    mounted: &BTreeMap<addr::MountName, PathBuf>,
    paths: &[String],
    interval: &mut Interval,
    worktree: &Assessed,
    foreign_cache: &mut check::ForeignAnchoringCache,
) -> Result<Option<Assessed>, Fail> {
    if !matches!(interval, Interval::Coincides) {
        return Ok(None);
    }
    let scoped_rows: Vec<&wire::PinRow> = rows
        .iter()
        .filter(|row| crate::check_armed::under(paths, &row.holder))
        .collect();
    if scoped_rows.is_empty() {
        return Ok(None);
    }

    // Phase 1: check holders FIRST so untracked/omitted WIP holders never enter
    // target resolution or trigger `MAX_CANDIDATES_PER_TARGET` failures.
    let repo = git::Repo::at(&root.0);
    let mut unique_holders: Vec<String> = scoped_rows.iter().map(|r| r.holder.clone()).collect();
    unique_holders.sort();
    unique_holders.dedup();
    let holder_refs: Vec<&Path> = unique_holders.iter().map(Path::new).collect();
    let holder_oids = match repo.index_blob_oids(&holder_refs) {
        Ok(oids) => oids,
        Err(fail) => {
            *interval = Interval::CannotAsk(format!("the object store could not be asked: {fail}"));
            return Ok(None);
        }
    };
    let mut index_map: BTreeMap<String, Option<String>> =
        unique_holders.into_iter().zip(holder_oids).collect();
    let unindexed_holders: BTreeSet<String> = index_map
        .iter()
        .filter(|(_, oid)| oid.is_none())
        .map(|(h, _)| h.clone())
        .collect();

    let indexed_rows: Vec<&wire::PinRow> = scoped_rows
        .iter()
        .copied()
        .filter(|row| !unindexed_holders.contains(&row.holder))
        .collect();

    // Phase 2: check ambient targets of INDEXED holders only.
    let mut target_query: BTreeSet<String> = BTreeSet::new();
    let mut exact_in_domain_targets: BTreeSet<String> = BTreeSet::new();
    let mut missing_ood_targets: BTreeSet<String> = BTreeSet::new();
    let mut ood_targets_to_check: Vec<String> = Vec::new();
    let mut non_exact_targets: Vec<String> = Vec::new();
    for row in &indexed_rows {
        let Some(obj) = row.object.as_deref() else {
            continue;
        };
        let Ok(parsed) = addr::Addr::parse(obj) else {
            continue;
        };
        if parsed.root().is_some() {
            continue;
        }
        let exact = format!("{obj}.md");
        if is_corpus_spelling(&exact) && is_walked_file(&root.0, &exact) {
            if domain.contains(Path::new(&exact)) {
                if std::fs::read(root.0.join(&exact))
                    .is_ok_and(|bytes| std::str::from_utf8(&bytes).is_ok())
                {
                    exact_in_domain_targets.insert(exact.clone());
                    target_query.insert(exact);
                } else if row.reason.as_deref() != Some("file-not-found") {
                    // Non-UTF-8 in-domain file is unserved in `build_corpus`;
                    // resolve as non-exact so the actual served target is checked.
                    non_exact_targets.push(exact);
                }
            } else if row.reason.as_deref() == Some("outside-hash-domain") {
                if worktree.report.pins.pending > 0 || worktree.report.pins.never > 0 {
                    ood_targets_to_check.push(exact.clone());
                    target_query.insert(exact);
                }
            } else if row.reason.as_deref() != Some("file-not-found") {
                // Out-of-domain file whose spelling resolved to an in-domain
                // alias: treat as non-exact so the in-domain target is checked.
                non_exact_targets.push(exact);
            }
        } else if is_corpus_spelling(&exact)
            && !domain.contains(Path::new(&exact))
            && row.reason.as_deref() == Some("file-not-found")
        {
            // Excluded target missing on disk may still be intact in the git
            // index; check the index so an unstaged disk deletion never refuses
            // a sound commit with red `file-not-found`.
            missing_ood_targets.insert(exact.clone());
            target_query.insert(exact);
        } else if row.reason.as_deref() != Some("file-not-found") {
            non_exact_targets.push(exact);
        }
    }
    non_exact_targets.sort();
    non_exact_targets.dedup();

    let mut resolved_non_exact: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !non_exact_targets.is_empty() {
        let candidates = resolution_candidates_uncapped(
            root,
            domain,
            &non_exact_targets,
            &mut IndexSide::default(),
        )?;
        let all_candidates: Vec<String> = candidates.iter().cloned().collect();
        let mut alias_names: Option<Vec<String>> = None;
        for exact in &non_exact_targets {
            let key = model::link_key(exact);
            let mut matched: Vec<String> = candidates
                .iter()
                .filter(|path| {
                    names_page(&key, path)
                        && std::fs::read(root.0.join(path))
                            .is_ok_and(|bytes| std::str::from_utf8(&bytes).is_ok())
                })
                .cloned()
                .collect();
            if matched.is_empty() {
                let had_unserved_path_match = candidates.iter().any(|path| names_page(&key, path));
                let pool: &[String] = if had_unserved_path_match {
                    if alias_names.is_none() {
                        let mut names = PageNames {
                            root,
                            domain,
                            walked: None,
                        };
                        alias_names = Some(names.declaring_aliases()?);
                    }
                    alias_names.as_deref().unwrap_or(&[])
                } else {
                    &all_candidates
                };
                let keys = BTreeSet::from([key]);
                matched = match pages_with_alias(&root.0, pool, &keys) {
                    Ok(aliased) => aliased,
                    Err(err) => {
                        *interval = Interval::CannotAsk(format!(
                            "cannot read alias frontmatter while verifying staged targets: {err}"
                        ));
                        return Ok(None);
                    }
                };
            }
            for path in &matched {
                target_query.insert(path.clone());
            }
            resolved_non_exact.insert(exact.clone(), matched);
        }
    }

    let unchecked_targets: Vec<String> = target_query
        .into_iter()
        .filter(|rel| !index_map.contains_key(rel.as_str()))
        .collect();
    if !unchecked_targets.is_empty() {
        let refs: Vec<&Path> = unchecked_targets.iter().map(Path::new).collect();
        let oids = match repo.index_blob_oids(&refs) {
            Ok(oids) => oids,
            Err(fail) => {
                *interval =
                    Interval::CannotAsk(format!("the object store could not be asked: {fail}"));
                return Ok(None);
            }
        };
        for (rel, oid) in unchecked_targets.into_iter().zip(oids) {
            index_map.insert(rel, oid);
        }
    }

    let mut unindexed_targets: BTreeSet<String> = BTreeSet::new();
    let mut absent_in_index: BTreeSet<String> = BTreeSet::new();
    let mut present_in_index_extra: BTreeSet<String> = BTreeSet::new();
    let mut recolor_holders: BTreeSet<String> = BTreeSet::new();
    for row in &indexed_rows {
        let Some(obj) = row.object.as_deref() else {
            continue;
        };
        let Ok(parsed) = addr::Addr::parse(obj) else {
            continue;
        };
        if parsed.root().is_some() {
            continue;
        }
        let exact = format!("{obj}.md");
        if exact_in_domain_targets.contains(&exact) {
            if index_map.get(&exact).and_then(Option::as_deref).is_none() {
                absent_in_index.insert(exact.clone());
                unindexed_targets.insert(exact);
                recolor_holders.insert(row.holder.clone());
            }
        } else if missing_ood_targets.contains(&exact) {
            if index_map.get(&exact).and_then(Option::as_deref).is_some() {
                present_in_index_extra.insert(exact.clone());
                recolor_holders.insert(row.holder.clone());
            }
        } else if let Some(matched) = resolved_non_exact.get(&exact) {
            let mut any_unindexed = false;
            for path in matched {
                if index_map.get(path).and_then(Option::as_deref).is_none() {
                    any_unindexed = true;
                    if domain.contains(Path::new(path)) {
                        absent_in_index.insert(path.clone());
                        unindexed_targets.insert(path.clone());
                    }
                }
            }
            if any_unindexed {
                recolor_holders.insert(row.holder.clone());
            }
        }
    }

    let mut ood_diverged: Vec<String> = Vec::new();
    if !ood_targets_to_check.is_empty() {
        ood_targets_to_check.sort();
        ood_targets_to_check.dedup();
        let ood_refs: Vec<&Path> = ood_targets_to_check.iter().map(Path::new).collect();
        for (rel, disk) in ood_targets_to_check.iter().zip(repo.blob_oids(&ood_refs)) {
            let idx = index_map.get(rel).and_then(Option::as_deref);
            match (disk, idx) {
                (Ok(disk_oid), Some(idx_oid)) if disk_oid.eq_ignore_ascii_case(idx_oid) => {}
                _ => ood_diverged.push(rel.clone()),
            }
        }
    }

    if unindexed_holders.is_empty() && recolor_holders.is_empty() && ood_diverged.is_empty() {
        return Ok(None);
    }

    let recolored_ambient: BTreeMap<String, Vec<wire::PinRow>> = if recolor_holders.is_empty() {
        BTreeMap::new()
    } else {
        match recolor_indexed_holders_ambient(
            root,
            domain,
            &repo,
            &recolor_holders,
            &mut index_map,
            &mut absent_in_index,
            &present_in_index_extra,
            &mut unindexed_targets,
        )? {
            Ok(map) => map,
            Err(detail) => {
                *interval = Interval::CannotAsk(detail);
                return Ok(None);
            }
        }
    };

    let mut staged_rows: Vec<wire::PinRow> = Vec::with_capacity(indexed_rows.len());
    let mut emitted_recolored: BTreeSet<String> = BTreeSet::new();
    for row in &indexed_rows {
        let is_foreign = row
            .object
            .as_deref()
            .and_then(|obj| addr::Addr::parse(obj).ok())
            .is_some_and(|parsed| parsed.root().is_some());
        if !is_foreign && recolor_holders.contains(&row.holder) {
            if emitted_recolored.insert(row.holder.clone())
                && let Some(fresh) = recolored_ambient.get(&row.holder)
            {
                staged_rows.extend(fresh.iter().cloned());
            }
            continue;
        }
        staged_rows.push((*row).clone());
    }

    let staged = assess_rows(
        root,
        domain,
        &staged_rows,
        mounted,
        paths,
        check::LiveSource::Index,
        Some(foreign_cache),
    )?;

    let worktree_orphans: BTreeSet<(&str, &str, &str)> = worktree
        .report
        .pins
        .orphaned
        .iter()
        .map(orphan_key)
        .collect();
    let staged_orphans: BTreeSet<(&str, &str, &str)> =
        staged.report.pins.orphaned.iter().map(orphan_key).collect();

    let mut diverged: Vec<String> = unindexed_holders
        .into_iter()
        .chain(unindexed_targets)
        .chain(present_in_index_extra)
        .chain(ood_diverged)
        .chain(
            staged
                .report
                .pins
                .orphaned
                .iter()
                .filter(|o| !worktree_orphans.contains(&orphan_key(o)))
                .map(|o| format!("{}.md", o.key)),
        )
        .chain(
            worktree
                .report
                .pins
                .orphaned
                .iter()
                .filter(|o| !staged_orphans.contains(&orphan_key(o)))
                .map(|o| o.src_path.clone()),
        )
        .collect();
    diverged.sort();
    diverged.dedup();

    if diverged.is_empty()
        && worktree.report.pins.cannot_ask.is_none()
        && let Some(detail) = staged.report.pins.cannot_ask
    {
        *interval = Interval::CannotAsk(detail);
        return Ok(None);
    }

    *interval = Interval::Diverges(StagedBytes {
        paths: diverged.clone(),
        files: fs::DomainFiles::default(),
        removed: BTreeSet::new(),
        present_extra: BTreeSet::new(),
        excluded_divergence: Vec::new(),
    });
    Ok(Some(Assessed {
        paths: diverged,
        report: staged.report,
    }))
}

/// Assess one interval off its pin rows — the resident daemon's
/// (`wire-contract.md` § A.13) or this process's own, one shape: sort the
/// colours and run the layer-0 core's anchoring questions.
fn assess_rows(
    root: &fs::WorkspaceRoot,
    domain: &fs::domain::Domain,
    rows: &[wire::PinRow],
    mounted: &BTreeMap<addr::MountName, PathBuf>,
    paths: &[String],
    ambient_live: check::LiveSource,
    foreign_cache: Option<&mut check::ForeignAnchoringCache>,
) -> Result<Assessed, Fail> {
    let mut pins = Vec::new();
    // `-- PATH…`: a pin counts where its holding page lies under the paths.
    for row in rows
        .iter()
        .filter(|row| crate::check_armed::under(paths, &row.holder))
    {
        let class =
            check::PinClass::of_words(&row.color, row.reason.as_deref()).ok_or_else(|| {
                Fail::tool(format!(
                    "the pin row of `{}` carries the colour `{}`, which this build does not know",
                    row.holder, row.color
                ))
            })?;
        pins.push(PinRow {
            src_path: row.holder.clone(),
            declared_ref: crate::pins_lane::declared_ref(row),
            class,
            label: crate::pins_lane::label(row),
        });
    }
    // The anchoring questions are asked for the hashed corpus's holders under
    // `paths` only — matching the pin rows above so `-- PATH…` never scans git
    // history for unrelated cards across the corpus.
    let objects: Vec<check::LockObject> = rows
        .iter()
        .filter(|row| {
            crate::check_armed::under(paths, &row.holder)
                && crate::pins_lane::holder_in_domain(domain, row)
        })
        .filter_map(|row| {
            Some(check::LockObject {
                src_path: row.holder.clone(),
                key: row.object.clone()?,
                hash: row.hash.clone()?,
            })
        })
        .collect();
    let core = timing::phase("check.core");
    let report =
        check::core_of_with_cache(root, &objects, &pins, mounted, ambient_live, foreign_cache);
    core.stop();
    Ok(Assessed {
        paths: Vec::new(),
        report,
    })
}

/// Each bound root the rows' objects name, with its path — the stores the
/// anchoring questions are asked of when the daemon coloured the rows.
fn mounted_stores(rows: &[wire::PinRow]) -> BTreeMap<addr::MountName, PathBuf> {
    let needed: BTreeSet<addr::MountName> = rows
        .iter()
        .filter_map(|row| {
            addr::Addr::parse(row.object.as_deref()?)
                .ok()?
                .root()
                .cloned()
        })
        .collect();
    if needed.is_empty() {
        return BTreeMap::new();
    }
    let env = config::Env::from_process();
    let Some(table) = config::resolve(&env)
        .ok()
        .and_then(|resolution| resolution.bind(&env).ok())
    else {
        return BTreeMap::new();
    };
    table
        .mounts()
        .iter()
        .filter_map(|mount| {
            let name = addr::MountName::parse(mount.name()).ok()?;
            if !needed.contains(&name) || mount.state().refuses() {
                return None;
            }
            Some((name, mount.canonical_path()?.to_path_buf()))
        })
        .collect()
}

/// The markdown under the root the hash domain does NOT carry, parsed as pin
/// SOURCES and nothing else.
///
/// `mrd pin` admits an out-of-domain holder and mints the pin at exit 0, so
/// these pages hold claims the workspace has made. Reading the pin plane from
/// the hashed corpus alone lets `--commit-gate` assert *every pin in the
/// interval holds* over a population it narrowed, and answer green over a
/// drifted pin (`docs/status.md`, the pin-population clause).
///
/// The exclusion is decided by the SAME predicate that decides the population —
/// `domain.contains` — and never by a path shape. A path-shaped test over a
/// content-defined population is blind to whatever the content rule excludes
/// that the path rule does not: the dot-segment floor and the
/// `meridian/domain.md` ignore list are two classes of one exclusion, and a
/// reading keyed to the first silently drops the second.
///
/// An unreadable member is SKIPPED here rather than refusing the verb: this
/// widens a population the caller already gets nothing from, so a failure to
/// read one leaves the assessment exactly where it stands today. It is never
/// counted as an absence of pins.
fn excluded_holders(root: &fs::WorkspaceRoot, outside: &[fs::ExcludedMarkdown]) -> model::Docs {
    let reading = timing::phase("check.excluded");
    let mut files: fs::DomainFiles = Vec::new();
    for md in outside {
        let Ok(bytes) = std::fs::read(root.0.join(&md.rel)) else {
            continue;
        };
        files.push((md.rel.clone(), bytes));
    }
    let (_index, docs, _unserved) = fs::build_corpus(files);
    reading.stop();
    docs
}

/// One interval's bytes, parsed into the corpus both the root scan and the assessment
/// read. Split out of [`assess`], which needs the corpus in hand before the mount
/// table exists. The unserved map is voiced right here and never leaves: the
/// domain-excluded census enumerates the declined class from the root
/// ([`crate::voice_excluded`]), which is structurally disjoint from it.
fn build_corpus(files: fs::DomainFiles) -> model::Docs {
    let (_index, docs, unserved) = fs::build_corpus(files);
    crate::voice_unserved(&unserved);
    docs
}

/// What git says about the interval a commit spans, before any corpus is read.
///
/// `git` commits the index, not the worktree — the two part company on `git add` +
/// edit, `git add -p`, `git commit <pathspec>`, `git stash`, and any concurrent
/// writer between `git add` and hook fire. A workspace that is not a git repository
/// has one interval, a supported state.
const DOMAIN_CHANGED_NOTICE: &str =
    "this commit changes the hash domain: staged check not run, run mrd check after it";

/// Whether the git index's domain config (`meridian/domain.md` or
/// `mdfs_config.yaml`) differs from the worktree's `domain`, or is unmerged, a
/// symlink, a gitlink, dual-configured, or invalid UTF-8 (`wire-contract.md`
/// §12.1). Returns `false` outside a git repo or on a git invocation error so
/// the normal lane reports `NoRepository` / `CannotAsk`.
fn staged_domain_changed(root: &fs::WorkspaceRoot, domain: &fs::domain::Domain) -> bool {
    let repo = git::Repo::at(&root.0);
    let config_paths = [
        fs::domain::DOMAIN_CONFIG_PATH.to_owned(),
        fs::domain::CONFIG_FILE_NAME.to_owned(),
    ];
    let Ok(entries) = repo.index_config_entries(&config_paths) else {
        return false;
    };
    let domain_md = entries.get(fs::domain::DOMAIN_CONFIG_PATH);
    let legacy_yaml = entries.get(fs::domain::CONFIG_FILE_NAME);
    match (domain_md, legacy_yaml) {
        (Some(git::IndexConfigEntry::NonRegular), _)
        | (_, Some(git::IndexConfigEntry::NonRegular))
        | (Some(_), Some(_)) => true,
        (Some(git::IndexConfigEntry::Regular(raw)), None) => match std::str::from_utf8(raw) {
            Ok(text) => fs::domain::Domain::from_markdown(text) != *domain,
            Err(_) => true,
        },
        (None, Some(git::IndexConfigEntry::Regular(raw))) => match std::str::from_utf8(raw) {
            Ok(text) => fs::domain::Domain::from_config(text) != *domain,
            Err(_) => true,
        },
        (None, None) => fs::domain::Domain::new() != *domain,
    }
}

/// Emit `--json` output when the staged check is skipped because the commit
/// changes the hash domain (§12.1).
fn emit_domain_changed_json(workspace: &Path, commit_gate: bool, require_pins: bool) {
    let mut value = json!({
        "workspace": workspace.display().to_string(),
        "red": false,
        "write_history": WRITE_HISTORY_NOT_ASSESSED,
        "notice": DOMAIN_CHANGED_NOTICE,
        "interval": {
            "state": "domain-changed",
            "spans_the_commit": false,
            "notice": DOMAIN_CHANGED_NOTICE,
            "cannot_ask_detail": Value::Null,
            "diverged_paths": [],
            "staged": Value::Null,
        },
    });
    if commit_gate {
        value["commit_gate"] = json!({
            "gated_interval": STAGED,
            "permits": true,
            "verdict": "domain-changed",
            "detail": DOMAIN_CHANGED_NOTICE,
            "gated_planes": ["pins"],
            "write_history": WRITE_HISTORY_NOT_ASSESSED,
            "pin_coverage": 0,
            "require_pins": require_pins,
        });
    }
    println!("{}", serde_json::to_string_pretty(&value).expect("json"));
}

enum StagedProbe {
    /// The interval is settled without the index's bytes.
    Settled(Interval),
    /// The index carries other bytes for these domain paths.
    Diverges {
        divergence: Vec<git::StagedPath>,
        paths: Vec<String>,
    },
}

fn bytes_mention_lock(bytes: &[u8]) -> bool {
    bytes
        .windows(b"meridian-lock".len())
        .any(|w| w == b"meridian-lock")
}

/// Whether a diverged path outside the hash domain is a markdown file carrying
/// a `meridian-lock` block in either its staged bytes or its worktree copy.
fn is_diverged_excluded_holder(
    root: &fs::WorkspaceRoot,
    rel: &str,
    staged_bytes: Option<&[u8]>,
) -> bool {
    if !is_md_path(rel) {
        return false;
    }
    if staged_bytes.is_some_and(bytes_mention_lock) {
        return true;
    }
    std::fs::read(root.0.join(rel)).is_ok_and(|disk| bytes_mention_lock(&disk))
}

fn probe_staged(root: &fs::WorkspaceRoot, domain: &fs::domain::Domain) -> StagedProbe {
    let repo = git::Repo::at(&root.0);
    let divergence = match repo.staged_divergence() {
        Ok(divergence) => divergence,
        // No repository, no index, nothing a commit here could record.
        Err(git::GitFail::NotARepo { .. }) => return StagedProbe::Settled(Interval::NoRepository),
        // Inside a repository and git could not answer — never the worktree answer
        // wearing a wider label.
        Err(other) => return StagedProbe::Settled(Interval::CannotAsk(other.to_string())),
    };
    let paths = divergence
        .iter()
        .filter(|(rel, bytes)| {
            domain.contains(Path::new(rel))
                || is_diverged_excluded_holder(root, rel, bytes.as_deref())
        })
        .map(|(rel, _)| rel.clone())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        // Nothing diverges, or everything that does is outside the hash domain
        // and carries no `meridian-lock` block — code, assets, a lock file — so
        // there is nothing here a second assessment could say.
        return StagedProbe::Settled(Interval::Coincides);
    }
    StagedProbe::Diverges { divergence, paths }
}

/// The interval the commit spans: the worktree snapshot with the index's bytes
/// overlaid, or the settled interval when the index carries nothing the worktree
/// does not.
fn staged_interval(
    probe: StagedProbe,
    domain: &fs::domain::Domain,
    worktree_files: &fs::DomainFiles,
) -> Interval {
    match probe {
        StagedProbe::Settled(interval) => interval,
        StagedProbe::Diverges { divergence, paths } => {
            let removed: BTreeSet<String> = divergence
                .iter()
                .filter(|(_, bytes)| bytes.is_none())
                .map(|(rel, _)| rel.clone())
                .collect();
            let present_extra: BTreeSet<String> = divergence
                .iter()
                .filter(|(rel, bytes)| bytes.is_some() && !domain.contains(Path::new(rel)))
                .map(|(rel, _)| rel.clone())
                .collect();
            let excluded_divergence: Vec<git::StagedPath> = divergence
                .iter()
                .filter(|(rel, _)| is_md_path(rel) && !domain.contains(Path::new(rel)))
                .cloned()
                .collect();
            let (files, _fold) = fs::overlay_snapshot(worktree_files, &divergence, domain);
            Interval::Diverges(StagedBytes {
                paths,
                files,
                removed,
                present_extra,
                excluded_divergence,
            })
        }
    }
}

/// The parsed `check` invocation: the output format (the `--core` flag names
/// layer 0 explicitly, the default today, so it carries no extra state).
#[derive(Debug)]
struct Check {
    format: Format,
    /// Also assess the interval a commit would record — the git index.
    ///
    /// Off by default: outside a commit the index is a staging area mid-edit, not a
    /// claim about anything. The pre-commit fence passes this flag, because at that
    /// instant the index is what is being committed.
    staged: bool,
    /// Ask the per-commit question instead of the corpus-wide one, and gate the exit
    /// on the interval a commit records alone. Implies [`Check::staged`] — there is
    /// no coherent commit gate without the index's interval.
    commit_gate: bool,
    /// Refuse a corpus that declares no pin (`--require-pins`). Opt-in, and only
    /// meaningful beside [`Check::commit_gate`] — passing it alone is refused as a
    /// bad invocation rather than silently ignored.
    require_pins: bool,
    /// The `-- PATH…` operands, as given: query rows and pins count under them
    /// only. Empty means the whole workspace.
    paths: Vec<String>,
}

impl Check {
    fn parse(args: &[String]) -> Result<Self, Fail> {
        let mut json = false;
        let mut staged = false;
        let mut commit_gate = false;
        let mut require_pins = false;
        let mut paths = Vec::new();
        let mut operands = false;
        for arg in args {
            if operands {
                paths.push(arg.clone());
                continue;
            }
            match arg.as_str() {
                "--" => operands = true,
                "--json" => json = true,
                // `--core` names layer 0 explicitly; it is the default today, so it
                // is accepted and needs no separate branch.
                "--core" => {}
                // git's own word for the index, deliberately (`git diff --staged`).
                "--staged" => staged = true,
                // The question, not a second interval: it names the caller — a
                // pre-commit gate — rather than a mechanism.
                "--commit-gate" => {
                    commit_gate = true;
                    staged = true;
                }
                // The strictness the caller chooses, kept a separate word from the
                // question itself: `--commit-gate` says which question, this says how
                // strict the answer must be.
                "--require-pins" => require_pins = true,
                flag if flag.starts_with('-') => {
                    return Err(Fail::tool(format!("unknown flag: {flag}")));
                }
                value => {
                    return Err(Fail::tool(format!("unexpected argument: {value}")));
                }
            }
        }
        // Refused rather than ignored: a caller who typed `--require-pins` believes
        // a gate is being tightened.
        if require_pins && !commit_gate {
            return Err(Fail::tool(
                "--require-pins tightens --commit-gate and means nothing without it: it says \
                 REFUSE a corpus that declares no pin, and only the commit gate refuses"
                    .to_string(),
            ));
        }
        Ok(Check {
            format: if json { Format::Json } else { Format::Human },
            staged,
            commit_gate,
            require_pins,
            paths,
        })
    }
}

/// Render the core verdict as a human block: the header, the interval line(s), the
/// write-history disclosure, one line per drifted claim, the pin plane, then the gate
/// and fence lines.
fn render_human(
    workspace: &Path,
    worktree: &CoreReport,
    interval: &Interval,
    staged: Option<&Assessed>,
    gate: Option<&Gate<'_>>,
    fence: &Fence,
    armed: &str,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "check core {}", workspace.display());
    let _ = writeln!(out, "  interval: {}", interval_line(interval));
    out.push_str(&render_report(worktree));
    if let Some(staged) = staged {
        out.push_str(&staged_interval_line(&staged.paths));
        out.push_str(&staged_predicate_line());
        out.push_str(&render_report(&staged.report));
    }
    // The gate block adds to the readings rather than replacing them: it says which
    // interval the exit answered for, without hiding a break it does not block on.
    if let Some(gate) = gate {
        let _ = writeln!(out, "  commit-gate: {} — {}", gate.word(), gate.detail());
        let _ = writeln!(
            out,
            "  gated on: {} — the interval a commit records, and nothing else; every other \
             reading above is REPORTED and gates nothing",
            gate.label
        );
    }
    // The armed plane: red rows and armed queries (`crate::check_armed`).
    out.push_str(armed);
    // The fence line comes last, after every reading that could have decided the
    // exit, because it is the one reading that could not have.
    out.push_str(&fence_lines(fence));
    out
}

/// State the interval whenever you state the check. The line is unconditional: a
/// reader may never have to infer which bytes a verdict rested on.
fn interval_line(interval: &Interval) -> String {
    match interval {
        Interval::NotAsked => format!(
            "{WORKTREE} — the bytes on disk. The git INDEX was not read, so this says nothing \
             about what a commit would record: `mrd check --staged` asks that question for pins"
        ),
        Interval::NoRepository => format!(
            "{WORKTREE} — this workspace is not a git repository, so there is no index and \
             nothing else a commit could record"
        ),
        Interval::Coincides => format!(
            "{WORKTREE} + {STAGED} — the index carries nothing the worktree does not, so one \
             pass answers for both and this IS the interval a commit would record"
        ),
        Interval::CannotAsk(detail) => format!(
            "{WORKTREE} only — {STAGED} could NOT be read ({detail}), and the refusal below is \
             that, not a verdict about your bytes"
        ),
        Interval::Diverges(staged) => format!(
            "{WORKTREE} — the bytes on disk; {} path(s) differ in the index and are assessed \
             separately below",
            staged.paths.len()
        ),
    }
}

/// The staged interval's own line, naming the paths a commit would record.
///
/// Extracted so a test can hold the line's promise: the PROSE sample is capped
/// by [`crate::capped_sample`], the COUNT is not (it rides [`interval_line`]
/// above, which prints `paths.len()` for the same population), and the complete
/// set stays on the machine answer as `diverged_paths`. A staged commit is
/// unbounded — a rebase or a generated tree stages thousands of paths — so the
/// uncapped join here was the same shape decision 0017 ended elsewhere
/// (card cap-convention-audit).
fn staged_interval_line(paths: &[String]) -> String {
    format!(
        "  interval: {STAGED} — the bytes a commit would record for {}\n",
        crate::capped_sample(paths)
    )
}

/// The predicate the staged interval asserts: the pin plane, over the bytes a commit
/// records.
fn staged_predicate_line() -> String {
    format!(
        "  {STAGED} asserts: every pin this corpus declares still holds against THESE bytes — \
         the ones a commit would record, which are not necessarily the ones on disk. Write \
         history is not assessed here either: the engine keeps no memory, so this says nothing \
         about how these bytes came to be staged\n"
    )
}

/// One interval's verdict lines — the disclosure, the claims, and the pin plane.
/// Shared by both intervals so a line can never exist for one and not the other.
fn render_report(report: &CoreReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    // The disclosure is mandatory: dropping it would leave a reader carrying the old,
    // wider green forward. It states the NARROWING — what the green stopped covering,
    // and where the answer lives — never the engine's mechanism: the WHY (the engine
    // keeps no memory) is docs/status.md's and `mrd --help`'s to teach, on demand,
    // not a footnote charged to every invocation (the report-voice law).
    let _ = writeln!(
        out,
        "  write_history: {WRITE_HISTORY_NOT_ASSESSED} — chain continuity and \
         last-receipt-vs-live are not checked; history is in git"
    );

    for claim in &report.drifted_claims {
        let _ = writeln!(
            out,
            "  claim not realised: {} — {}",
            claim.selector, claim.detail
        );
    }

    // ── the pin plane ───────────────────────────────────────────────────────
    // Two lines, always both present, because their silences mean different things:
    // `pins:` reads the claim plane (did the content drift) and `anchoring:` reads
    // the retrieval plane (is the blob durably held).
    let pins = &report.pins;
    if pins.red.is_empty() && pins.grey.is_empty() && pins.unattested.is_empty() {
        let _ = writeln!(out, "  pins: green");
    } else {
        // Every row, gating and not — the enumeration is COMPLETE, never
        // worst-of. The unattested rows are NAMED here and gate nothing
        // (§12.1 enumerator clause); their own reason word says which they are.
        for pin in pins.red.iter().chain(pins.every_grey()) {
            let _ = writeln!(out, "  pins: {}", pin_line(pin));
        }
    }
    // The anchoring three-state with its population beside it: an empty orphan list
    // means one thing over fifty pinned blobs and another over none. The sight line
    // is stated before the reading it bounds.
    // D-F narrowed this population to UNMOUNTED roots only: a mounted root's
    // form-3 rows are asked of that root's own store and counted in the
    // three-state reading above.
    if !pins.out_of_jurisdiction.is_empty() {
        let _ = writeln!(
            out,
            "  anchoring scope: {} pin{} in unmounted roots' object stores, NOT measured here — {}",
            pins.out_of_jurisdiction.len(),
            if pins.out_of_jurisdiction.len() == 1 {
                ""
            } else {
                "s"
            },
            // Capped prose, complete wire: the count is in this same sentence
            // and the whole set rides `anchoring_out_of_jurisdiction.refs` on
            // `--json`. The separator normalises to the house spelling — one
            // `capped_sample` for every human face (card cap-convention-audit).
            crate::capped_sample(&pins.out_of_jurisdiction)
        );
    }
    if let Some(detail) = &pins.cannot_ask {
        let _ = writeln!(out, "  anchoring: {GREY_CANNOT_ASSESS} — {detail}");
    } else if pins.asked() == 0 {
        let _ = writeln!(out, "  anchoring: no pinned objects");
    } else {
        let _ = writeln!(
            out,
            "  anchoring: {} {} · {} {} · {} {}",
            pins.anchored,
            ObjectAnchor::Anchored.word(),
            pins.pending,
            ObjectAnchor::PendingAnchor.word(),
            pins.never,
            ObjectAnchor::NeverAnchored.word()
        );
        if pins.pending > 0 {
            let _ = writeln!(out, "  {PENDING_ANCHOR_TTL}");
        }
        for orphan in &pins.orphaned {
            let _ = writeln!(
                out,
                "  anchoring: {} ORPHANED — {} objects.{} ({}) is reachable from no ref and the \
                 file hashes to {} now, so no commit will anchor it",
                orphan.state.word(),
                orphan.src_path,
                orphan.key,
                orphan.blob_sha,
                orphan.live
            );
        }
    }

    // ── the run plane ───────────────────────────────────────────────────────
    // Pre-exec receipts with no completion. Reported, never gated on — like the
    // fence line, this does not move check's exit.
    if let Some(rendered) = check::orphan::render(&report.orphans) {
        let _ = writeln!(out, "{rendered}");
    }
    out
}

/// One pin row as a render line: the page, the ref it declares, and the colour
/// label its one computer produced. Never re-spells a reason word.
fn pin_line(pin: &PinRow) -> String {
    if pin.declared_ref.is_empty() {
        format!("{} — {}", pin.label, pin.src_path)
    } else {
        format!("{} — {} → {}", pin.label, pin.src_path, pin.declared_ref)
    }
}

/// The `--json` shape: the workspace plus the core object (the drifted claims), the
/// write-history disclosure, and the top-level `red` verdict.
fn to_json(
    workspace: &Path,
    worktree: &CoreReport,
    interval: &Interval,
    staged: Option<&Assessed>,
    gate: Option<&Gate<'_>>,
    fence: &Fence,
) -> Value {
    let mut value = interval_json(workspace, worktree);
    // `red` is the verdict, so it is worst-of across intervals; the per-interval
    // detail stays under `core`/`pins` (worktree) and `interval.staged`.
    let refuses_staged = staged.is_some_and(|s| s.report.is_red());
    value["red"] = Value::Bool(worktree.is_red() || refuses_staged);
    value["interval"] = json!({
        // The state, not merely the list — `asked: false` and "asked, and the
        // index adds nothing" are different facts.
        "state": match interval {
            Interval::NotAsked => "not-asked",
            Interval::NoRepository => "no-repository",
            Interval::Coincides => "coincides",
            Interval::Diverges(_) => "diverges",
            Interval::CannotAsk(_) => GREY_CANNOT_ASSESS,
        },
        "spans_the_commit": matches!(interval, Interval::Coincides | Interval::NoRepository)
            || staged.is_some(),
        "cannot_ask_detail": match interval {
            Interval::CannotAsk(detail) => Value::String(detail.clone()),
            _ => Value::Null,
        },
        "diverged_paths": staged.map(|s| s.paths.clone()).unwrap_or_default(),
        "staged": match staged {
            None => Value::Null,
            Some(staged) => interval_json(workspace, &staged.report),
        },
    });
    // The key is absent when the scoped question was not asked — this face's own
    // law, stated at [`interval_json`]: an absent field reads as "not checked". A
    // `null` would say the gate was asked and had nothing to say.
    if let Some(gate) = gate {
        value["commit_gate"] = json!({
            "gated_interval": gate.label,
            "permits": gate.permits(),
            "verdict": gate.word(),
            "detail": gate.detail(),
            "gated_planes": ["pins"],
            "write_history": WRITE_HISTORY_NOT_ASSESSED,
            // The population the gate read: `permits: true` over `pin_coverage: 0`
            // and over `pin_coverage: 50` are different assurances.
            "pin_coverage": gate.pins.declared,
            "require_pins": gate.require_pins,
        });
    }
    // Top-level, never inside [`interval_json`]: the fence is a reading of the
    // checkout, not per-interval, and it is taken on every run.
    value["fence"] = fence_json(fence);
    value
}

/// One interval's verdict as the `check --json` object.
///
/// This face's law: an absent field reads as "not checked" — a `null` would assert
/// a read that never happened. `write_history` is not a colour and not a detector;
/// it is the statement that this verb does not look.
fn interval_json(workspace: &Path, report: &CoreReport) -> Value {
    let claims: Vec<Value> = report
        .drifted_claims
        .iter()
        .map(|c| json!({ "selector": c.selector, "detail": c.detail }))
        .collect();
    json!({
        "workspace": workspace.display().to_string(),
        "red": report.is_red(),
        "write_history": WRITE_HISTORY_NOT_ASSESSED,
        "core": { "drifted_claims": claims },
        "pins": pins_json(report),
    })
}

/// The `pins` block: the claim plane's findings and the retrieval plane's anchoring
/// reading, each carrying its own reason word verbatim.
fn pins_json(report: &CoreReport) -> Value {
    let pins = &report.pins;
    let row = |p: &PinRow| json!({ "src_path": p.src_path, "declared_ref": p.declared_ref, "color": p.label });
    let orphaned: Vec<Value> = pins
        .orphaned
        .iter()
        .map(|o| {
            json!({
                "src_path": o.src_path,
                "key": o.key,
                "blob_sha": o.blob_sha,
                "state": o.state.word(),
                "live": o.live,
                "nudge": PENDING_ANCHOR_TTL,
            })
        })
        .collect();
    json!({
        "red": pins.red.iter().map(row).collect::<Vec<_>>(),
        "grey": pins.grey.iter().map(row).collect::<Vec<_>>(),
        // The sight line for the CLAIM plane, beside `anchoring_out_of_jurisdiction`
        // for the retrieval plane: pins whose target the hash domain excludes.
        // Reported, never gated (§12.1 verdict-plane clause). Its own key rather
        // than a member of `grey`, so a scripted caller gating on `grey` keeps
        // refusing for want of a measure and never for a declared exclusion —
        // and so the exclusion is never silent on this face either.
        "unattested": pins.unattested.iter().map(row).collect::<Vec<_>>(),
        "anchoring": match &pins.cannot_ask {
            Some(_) => Value::Null,
            // The three-state reading plus its population: an empty `orphaned` over
            // `asked: 0` is a reading of nothing, not a clean bill.
            None => json!({
                "asked": pins.asked(),
                "anchored": pins.anchored,
                "pending_anchor": pins.pending,
                "never_anchored": pins.never,
                "orphaned": orphaned,
            }),
        },
        "anchoring_cannot_assess": match &pins.cannot_ask {
            Some(detail) => json!({ "reason": GREY_CANNOT_ASSESS, "detail": detail }),
            None => Value::Null,
        },
        // The sight line — the population this plane did not measure, because those
        // blobs live in another root's object store. Count and refs: a bare count
        // cannot be acted on.
        "anchoring_out_of_jurisdiction": json!({
            "count": pins.out_of_jurisdiction.len(),
            "refs": pins.out_of_jurisdiction,
            "owner": "u13_per_root_anchoring",
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_core_and_json() {
        let c = Check::parse(&["--core".to_string(), "--json".to_string()]).expect("parse");
        assert!(matches!(c.format, Format::Json));
        assert!(
            !c.staged,
            "the index is read only when ASKED: a bare invocation answers about the \
             worktree, because an unstaged governed write is the ordinary state of \
             every working repository"
        );
    }

    #[test]
    fn scoped_gate_predicate_excludes_non_gate_and_root_paths() {
        assert!(is_scoped_gate(true, &["agents/x/x.md".to_string()]));
        assert!(!is_scoped_gate(false, &["agents/x/x.md".to_string()]));
        assert!(!is_scoped_gate(true, &[String::new()]));
        assert!(!is_scoped_gate(true, &[]));
        assert!(!is_scoped_gate(
            true,
            &["agents/x/x.md".to_string(), String::new()]
        ));
    }

    #[test]
    fn parse_accepts_staged_and_it_is_off_by_default() {
        let c = Check::parse(&["--staged".to_string()]).expect("parse");
        assert!(c.staged, "the interval a commit records was asked for");
        assert!(
            !Check::parse(&[]).expect("parse").staged,
            "and the default is OFF — the fence passes the flag, nothing else has to"
        );
    }

    #[test]
    fn parse_rejects_unknown_flag() {
        assert_eq!(Check::parse(&["--nope".to_string()]).unwrap_err().code, 2);
    }

    /// `--commit-gate` implies `--staged`: the interval it gates on is the one the
    /// index carries, and a gate without it would read the wrong bytes.
    #[test]
    fn commit_gate_implies_staged_and_is_off_by_default() {
        let c = Check::parse(&["--commit-gate".to_string()]).expect("parse");
        assert!(c.commit_gate, "the scoped question was asked");
        assert!(
            c.staged,
            "and it brought the interval a commit records with it"
        );
        let plain = Check::parse(&["--staged".to_string()]).expect("parse");
        assert!(
            !plain.commit_gate,
            "while `--staged` alone still asks the corpus-wide question — the \
             shipped invocation keeps its shipped meaning"
        );
    }

    /// A pin plane with nothing to report — the gate's passing input. `declared: 1`
    /// on purpose: a plane that was asked something is a different input from one
    /// that was asked nothing ([`no_pins_declared`]).
    fn holding_pins() -> PinPlane {
        PinPlane {
            red: Vec::new(),
            grey: Vec::new(),
            unattested: Vec::new(),
            orphaned: Vec::new(),
            anchored: 0,
            pending: 0,
            never: 0,
            cannot_ask: None,
            declared: 1,
            out_of_jurisdiction: Vec::new(),
        }
    }

    /// A corpus that declares no pin — clean, and covering nothing.
    fn no_pins_declared() -> PinPlane {
        PinPlane {
            declared: 0,
            ..holding_pins()
        }
    }

    fn pin(color: &model::selector::Color, label: &str) -> PinRow {
        PinRow {
            src_path: "claim.md".to_string(),
            declared_ref: "source.md#S".to_string(),
            class: check::PinClass::of(color),
            label: label.to_string(),
        }
    }

    /// The gate passes on the plane it actually reads, and says so in a word that
    /// claims nothing more.
    #[test]
    fn a_holding_pin_plane_permits_and_the_word_claims_only_the_plane_it_read() {
        let pins = holding_pins();
        let gate = Gate {
            label: WORKTREE,
            pins: &pins,
            require_pins: false,
        };
        assert!(
            gate.permits(),
            "nothing was found and nothing was unreadable"
        );
        assert_eq!(
            gate.word(),
            PINS_HOLD,
            "the word names the plane that answered"
        );
        assert!(gate.exit().is_ok(), "so the commit proceeds");
        assert!(
            !gate.word().contains("accounted"),
            "the record-era vocabulary must not come back — there is no record to \
             account for anything"
        );
        assert!(
            gate.detail().contains("write history is not assessed"),
            "and the pass names the narrowing rather than implying a wider check: {}",
            gate.detail()
        );
        assert!(
            !gate.detail().contains("no memory"),
            "the mechanism WHY is docs/--help teaching, never a footnote on the \
             verdict detail (report-voice pass): {}",
            gate.detail()
        );
    }

    /// Zero pins passes by default — vacuous truth, not unknown: over no pins
    /// "does the world still match the pins" is vacuously yes.
    #[test]
    fn a_corpus_that_declares_no_pin_permits_by_default() {
        let pins = no_pins_declared();
        let gate = Gate {
            label: WORKTREE,
            pins: &pins,
            require_pins: false,
        };
        assert!(gate.permits(), "nothing was asked, so nothing is unknown");
        assert_eq!(gate.word(), PINS_HOLD);
        assert!(gate.exit().is_ok());
    }

    /// The fail-closed doctrine, preserved as the caller's choice: the same plane
    /// under `--require-pins` refuses — with its own word, never grey's.
    #[test]
    fn require_pins_turns_zero_coverage_into_a_refusal() {
        let pins = no_pins_declared();
        let gate = Gate {
            label: WORKTREE,
            pins: &pins,
            require_pins: true,
        };
        assert!(
            !gate.permits(),
            "the caller asked for coverage and got none"
        );
        assert_eq!(
            gate.word(),
            NO_COVERAGE,
            "its own word — grey would say the gate tried and failed, and it did not try"
        );
        assert_ne!(
            gate.word(),
            GREY_CANNOT_ASSESS,
            "the two are distinct facts and must stay distinct words"
        );
        assert!(gate.exit().is_err(), "and it fails CLOSED, as asked");

        // The other direction, same flag: coverage present ⇒ the flag is silent.
        let covered = holding_pins();
        let strict = Gate {
            label: WORKTREE,
            pins: &covered,
            require_pins: true,
        };
        assert!(
            strict.permits(),
            "the flag refuses ABSENCE of coverage, never coverage itself — a flag \
             that refused both would be a gate wired shut"
        );
    }

    /// A red pin refuses, and the gate is load-bearing in that direction.
    #[test]
    fn a_red_pin_refuses_the_commit() {
        let pins = PinPlane {
            red: vec![pin(
                &model::selector::Color::Red(model::selector::RedReason::Drifted),
                "red content-drifted",
            )],
            ..holding_pins()
        };
        let gate = Gate {
            label: STAGED,
            pins: &pins,
            require_pins: false,
        };
        assert!(
            !gate.permits(),
            "the ledger claims content that is not there"
        );
        assert_eq!(gate.word(), RED);
        let err = gate.exit().expect_err("a red pin is a refusal");
        assert!(
            format!("{err:?}").contains(STAGED),
            "and the refusal names the interval, so a reader can locate it"
        );
    }

    /// Unknown is not clean: a grey pin refuses on the same leg as a red one, and
    /// carries the distinct reason word.
    #[test]
    fn an_unreadable_pin_plane_refuses_as_an_absence_and_not_as_a_finding() {
        let pins = PinPlane {
            grey: vec![pin(
                &model::selector::Color::Grey(model::selector::GreyReason::Ambiguous),
                "grey unmounted",
            )],
            ..holding_pins()
        };
        let gate = Gate {
            label: WORKTREE,
            pins: &pins,
            require_pins: false,
        };
        assert!(!gate.permits(), "an unread plane is not a clean one");
        assert_eq!(
            gate.word(),
            GREY_CANNOT_ASSESS,
            "and it is never spelled as a finding — nobody was accused"
        );
        assert!(gate.exit().is_err(), "while still failing CLOSED");
    }

    /// An object store that could not be asked is the other grey antecedent, and it
    /// refuses too.
    #[test]
    fn an_unaskable_object_store_refuses_the_commit() {
        let pins = PinPlane {
            cannot_ask: Some("the object store could not be asked".to_string()),
            ..holding_pins()
        };
        let gate = Gate {
            label: WORKTREE,
            pins: &pins,
            require_pins: false,
        };
        assert!(!gate.permits());
        assert_eq!(gate.word(), GREY_CANNOT_ASSESS);
    }

    /// A report holding both colours — the shape `mrd-dogfood` s14-70 measured
    /// on the live corpus: red pins beside one grey.
    fn red_beside_grey() -> CoreReport {
        CoreReport {
            drifted_claims: vec![check::ClaimFinding {
                selector: "target.md#Beta".to_string(),
                detail: "observed != expected".to_string(),
            }],
            pins: PinPlane {
                red: vec![pin(
                    &model::selector::Color::Red(model::selector::RedReason::Drifted),
                    "red content-drifted",
                )],
                grey: vec![pin(
                    &model::selector::Color::Grey(model::selector::GreyReason::Ambiguous),
                    "grey unverifiable-fingerprint",
                )],
                ..holding_pins()
            },
            orphans: Vec::new(),
        }
    }

    /// The masking probe: with reds present the grey is still counted and named.
    /// v1.0.0 returned the red summary alone — "4 findings" while five questions
    /// stood — so an operator who fixed the list believed the corpus clean.
    #[test]
    fn the_findings_list_keeps_the_grey_beside_the_reds() {
        let report = red_beside_grey();
        let refusal = worst_of_exit(&report, None, &[]).expect_err("reds refuse");
        let text = format!("{refusal:?}");
        assert!(
            text.contains("3 findings"),
            "the count is everything listed — one claim, one red pin, one grey pin: {text}"
        );
        assert!(
            text.contains("grey unverifiable-fingerprint"),
            "the grey is NAMED, not merely counted: {text}"
        );
        assert!(
            text.contains("red content-drifted"),
            "and the reds keep their lines: {text}"
        );
        let red_at = text.find("red content-drifted").expect("red line");
        let grey_at = text
            .find("grey unverifiable-fingerprint")
            .expect("grey line");
        assert!(
            red_at < grey_at,
            "worst-of ORDER survives — the selection is what stopped being worst-of: {text}"
        );
    }

    /// The control (s14-40): the same grey with no red anywhere is still the
    /// one-finding list, on the same leg. Unmasking must not have changed it.
    #[test]
    fn a_lone_grey_is_still_the_whole_list() {
        let report = CoreReport {
            drifted_claims: Vec::new(),
            pins: PinPlane {
                grey: vec![pin(
                    &model::selector::Color::Grey(model::selector::GreyReason::Ambiguous),
                    "grey unverifiable-fingerprint",
                )],
                ..holding_pins()
            },
            orphans: Vec::new(),
        };
        let refusal = worst_of_exit(&report, None, &[]).expect_err("grey fails closed");
        let text = format!("{refusal:?}");
        assert!(text.contains("1 finding"), "{text}");
        assert!(text.contains("grey unverifiable-fingerprint"), "{text}");
    }

    /// A green report exits 0 — the widened list must not invent a refusal.
    #[test]
    fn a_green_report_still_exits_zero() {
        let report = CoreReport {
            drifted_claims: Vec::new(),
            pins: holding_pins(),
            orphans: Vec::new(),
        };
        assert!(worst_of_exit(&report, None, &[]).is_ok());
    }

    #[test]
    fn parse_rejects_stray_positional() {
        assert_eq!(Check::parse(&["extra".to_string()]).unwrap_err().code, 2);
    }

    fn paths(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("staged/file{i:02}.md")).collect()
    }

    /// The staged interval names a BOUNDED sample of the diverging paths. The
    /// count is not on this line by design — `interval_line` prints
    /// `paths.len()` for the same population — and `diverged_paths` on
    /// `--json` stays the complete carrier.
    #[test]
    fn the_staged_interval_line_samples_the_paths() {
        let all = paths(40);
        let said = staged_interval_line(&all);

        // Positive control first: a bound is trivially satisfied by an absent line.
        assert!(
            said.contains("the bytes a commit would record"),
            "the staged line did not fire, so this gate would pass vacuously: {said}"
        );
        let rest = all.len() - crate::EXCLUDED_SHOWN;
        assert!(
            said.contains(&format!("and {rest} more")),
            "the line must say how many paths it did NOT name — a sample that \
             does not admit it is a sample reads as the whole list: {said}"
        );
        let named = all.iter().filter(|p| said.contains(p.as_str())).count();
        assert_eq!(
            named,
            crate::EXCLUDED_SHOWN,
            "the line named {named} paths; the cap is {}. A rebase or a \
             generated tree stages thousands: {said}",
            crate::EXCLUDED_SHOWN
        );

        // And the count the operator needs is still voiced, uncapped, beside it.
        let interval = interval_line(&Interval::Diverges(StagedBytes {
            paths: all.clone(),
            files: fs::DomainFiles::default(),
            removed: BTreeSet::new(),
            present_extra: BTreeSet::new(),
            excluded_divergence: Vec::new(),
        }));
        assert!(
            interval.contains(&format!("{} path(s) differ", all.len())),
            "the FULL count must survive the cap — it is the half that keeps \
             the divergence non-silent: {interval}"
        );
    }

    /// A population under the cap is named in full and claims no remainder — a
    /// remainder clause that fires at zero teaches readers to ignore it.
    #[test]
    fn a_short_staged_list_is_named_in_full() {
        let all = paths(2);
        let said = staged_interval_line(&all);
        for path in &all {
            assert!(said.contains(path.as_str()), "{path} must be named: {said}");
        }
        assert!(
            !said.contains(" more"),
            "there is no remainder, so the line must not claim one: {said}"
        );
    }

    fn jurisdiction_report(refs: Vec<String>) -> CoreReport {
        CoreReport {
            drifted_claims: Vec::new(),
            pins: PinPlane {
                out_of_jurisdiction: refs,
                ..holding_pins()
            },
            orphans: Vec::new(),
        }
    }

    /// The out-of-jurisdiction line states the FULL count and samples the refs.
    /// The complete set rides `anchoring_out_of_jurisdiction.refs` on `--json`.
    #[test]
    fn the_out_of_jurisdiction_line_counts_all_and_samples_the_refs() {
        let refs: Vec<String> = (0..25).map(|i| format!("outside{i:02}.md#S")).collect();
        let said = render_report(&jurisdiction_report(refs.clone()));

        assert!(
            said.contains("anchoring scope:"),
            "the line did not fire, so this gate would pass vacuously: {said}"
        );
        assert!(
            said.contains(&format!("{} pins in unmounted roots", refs.len())),
            "the COUNT is never capped — it is what makes the skip non-silent: {said}"
        );
        let rest = refs.len() - crate::EXCLUDED_SHOWN;
        assert!(
            said.contains(&format!("and {rest} more")),
            "the line must admit the remainder: {said}"
        );
        let named = refs.iter().filter(|r| said.contains(r.as_str())).count();
        assert_eq!(
            named,
            crate::EXCLUDED_SHOWN,
            "the line named {named} refs; the cap is {}: {said}",
            crate::EXCLUDED_SHOWN
        );
    }

    /// Under the cap: named in full, no remainder clause, and the singular
    /// still agrees with the count.
    #[test]
    fn a_short_out_of_jurisdiction_list_is_named_in_full() {
        let said = render_report(&jurisdiction_report(vec!["outside.md#S".to_string()]));
        assert!(
            said.contains("1 pin in unmounted roots"),
            "one ref stays singular: {said}"
        );
        assert!(
            said.contains("outside.md#S"),
            "the lone ref is named: {said}"
        );
        assert!(
            !said.contains(" more"),
            "there is no remainder, so the line must not claim one: {said}"
        );
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn staged_domain_changed_detects_diverged_unmerged_symlink_gitlink_and_dual() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let ws = dir.path();
        git_ok(ws, &["init", "-q"]);
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        let domain_incl = "---\nversion: 2\nignore:\n  - \"meridian/**\"\n---\n# Domain\n";
        let domain_excl =
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\n  - \"notes/**\"\n---\n# Domain\n";
        std::fs::write(ws.join("meridian/domain.md"), domain_incl).unwrap();
        git_ok(ws, &["add", "meridian/domain.md"]);
        git_ok(ws, &["commit", "-q", "-m", "init"]);

        let root = fs::WorkspaceRoot(ws.to_path_buf());
        let wt_domain = fs::domain::Domain::load(&root).expect("load wt domain");
        // Clean committed config matches index.
        assert!(!staged_domain_changed(&root, &wt_domain));

        // 1) Diverged worktree vs staged config.
        std::fs::write(ws.join("meridian/domain.md"), domain_excl).unwrap();
        let wt_excl = fs::domain::Domain::load(&root).expect("load wt excl");
        assert!(staged_domain_changed(&root, &wt_excl));

        // Restoring worktree to match index returns false.
        std::fs::write(ws.join("meridian/domain.md"), domain_incl).unwrap();
        assert!(!staged_domain_changed(&root, &wt_domain));

        // 2) Dual config staged in index.
        std::fs::write(ws.join("mdfs_config.yaml"), "version: 2\n").unwrap();
        git_ok(ws, &["add", "mdfs_config.yaml"]);
        assert!(staged_domain_changed(&root, &wt_domain));
        git_ok(ws, &["rm", "-q", "-f", "mdfs_config.yaml"]);
        assert!(!staged_domain_changed(&root, &wt_domain));

        // 3) Symlink (mode 120000) in index for meridian/domain.md.
        let blob_out = std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"../outside.md")
                    .unwrap();
                child.wait_with_output()
            })
            .expect("hash-object");
        assert!(blob_out.status.success());
        let link_oid = String::from_utf8(blob_out.stdout)
            .unwrap()
            .trim()
            .to_owned();
        git_ok(
            ws,
            &[
                "update-index",
                "--cacheinfo",
                &format!("120000,{link_oid},meridian/domain.md"),
            ],
        );
        assert!(staged_domain_changed(&root, &wt_domain));

        // 4) Unmerged (stage 1) entry in index for meridian/domain.md.
        let index_info = format!(
            "0 {zero}\tmeridian/domain.md\n100644 {link_oid} 1\tmeridian/domain.md\n",
            zero = "0".repeat(40)
        );
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("update-index");
        {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(index_info.as_bytes())
                .unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert!(staged_domain_changed(&root, &wt_domain));

        // 5) Gitlink (mode 160000) in index for meridian/domain.md.
        let head_out = std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        let head_oid = String::from_utf8(head_out.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let gitlink_info = format!(
            "0 {zero}\tmeridian/domain.md\n160000 {head_oid} 0\tmeridian/domain.md\n",
            zero = "0".repeat(40)
        );
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(ws)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("update-index");
        {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(gitlink_info.as_bytes())
                .unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert!(staged_domain_changed(&root, &wt_domain));
    }

    #[test]
    fn staged_excluded_target_presence_and_absence_follow_git_index() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let ws = dir.path();
        git_ok(ws, &["init", "-q"]);
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::create_dir_all(ws.join("notes")).unwrap();
        std::fs::write(
            ws.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\n  - \"notes/**\"\n---\n# Domain\n",
        )
        .unwrap();
        std::fs::write(ws.join("notes/target.md"), "# Target\n\n## Sec\n\nBody.\n").unwrap();
        let bogus_fp = format!("fp1.span2.b3.{}", "ab".repeat(32));
        std::fs::write(
            ws.join("holder.md"),
            format!(
                "# Holder\n\n```meridian-lock\nversion: 2\npins:\n  - object: \"[[notes/target]]\"\n    hash: \"0000000000000000\"\n    path: [\"Target\", \"Sec\"]\n    fingerprint: \"{bogus_fp}\"\n```\n"
            ),
        )
        .unwrap();
        std::fs::write(ws.join("other.md"), "# Other\n\nBody.\n").unwrap();
        git_ok(
            ws,
            &[
                "add",
                "meridian/domain.md",
                "notes/target.md",
                "holder.md",
                "other.md",
            ],
        );
        git_ok(ws, &["commit", "-q", "-m", "init"]);

        let root = fs::WorkspaceRoot(ws.to_path_buf());
        let wt_domain = fs::domain::Domain::load(&root).expect("load wt domain");

        // 1) Intact indexed excluded target deleted ONLY on disk (no other divergence):
        // worktree sees red file-not-found, staged MUST see grey outside-hash-domain (permits commit).
        std::fs::remove_file(ws.join("notes/target.md")).unwrap();
        let probe_solo = probe_staged(&root, &wt_domain);
        let built_solo = assess_in_process(&root, &wt_domain, probe_solo, &[], None).unwrap();
        assert_eq!(built_solo.worktree.report.pins.red.len(), 1);
        let staged_solo = built_solo.staged.expect("reconciled staged assessment");
        assert_eq!(
            staged_solo.report.pins.red.len(),
            0,
            "indexed excluded target deleted only on disk must not be RED on staged (solo): {:?}",
            staged_solo.report.pins
        );
        assert_eq!(staged_solo.report.pins.unattested.len(), 1);

        // 2) Same under assess_scoped (`-- holder.md`).
        let scoped = assess_scoped(&root, &wt_domain, &["holder.md".to_owned()], true).unwrap();
        let ScopedOutcome::Built(scoped_built) = scoped else {
            panic!("expected scoped built");
        };
        let scoped_staged = scoped_built.staged.expect("scoped staged assessment");
        assert_eq!(
            scoped_staged.report.pins.red.len(),
            0,
            "indexed excluded target deleted only on disk must not be RED in assess_scoped: {:?}",
            scoped_staged.report.pins
        );
        assert_eq!(scoped_staged.report.pins.unattested.len(), 1);

        // 3) Same with an unrelated unstaged in-domain edit (Interval::Diverges).
        std::fs::write(ws.join("other.md"), "# Other\n\nEdited unstaged.\n").unwrap();
        let probe_div = probe_staged(&root, &wt_domain);
        let built_div = assess_in_process(&root, &wt_domain, probe_div, &[], None).unwrap();
        let staged_div = built_div.staged.expect("staged assessment");
        assert_eq!(
            staged_div.report.pins.red.len(),
            0,
            "indexed excluded target deleted only on disk must not be RED on Diverges: {:?}",
            staged_div.report.pins
        );
        assert_eq!(staged_div.report.pins.unattested.len(), 1);

        // 4) Reverse: git rm --cached notes/target.md while file stays on disk + unstaged in-domain edit:
        // staged MUST see red file-not-found (target absent from commit).
        std::fs::write(ws.join("notes/target.md"), "# Target\n\n## Sec\n\nBody.\n").unwrap();
        git_ok(ws, &["rm", "-q", "--cached", "notes/target.md"]);
        let probe_rm = probe_staged(&root, &wt_domain);
        let built_rm = assess_in_process(&root, &wt_domain, probe_rm, &[], None).unwrap();
        let staged_rm = built_rm.staged.expect("staged assessment");
        assert_eq!(
            staged_rm.report.pins.red.len(),
            1,
            "git rm --cached of excluded target must be RED on Diverges even when file stays on disk: {:?}",
            staged_rm.report.pins
        );
    }
}
