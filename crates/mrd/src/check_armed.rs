//! `mrd check`'s armed plane (`docs/armed-plane.md` § Part A3): the armed rows
//! verified by the write door's own law, and every armed `rules/query` run over
//! the check's snapshot.
//!
//! The rows are verified through [`policy::armed::ArmedArtifact::verify`] —
//! the `verify_rows` law the door applies — so `off` rows are inert here as
//! there. Each firing row whose page carries a query leg runs its SQL through
//! the resident daemon's § A.11 `sql` door (default entry-current lane,
//! verifying the base-plane witness `_meridian_view.base_fold` and refusing any
//! non-entry-current state word) when a daemon serves the workspace and
//! advertises `sql`, or against ONE `:memory:` projection
//! ([`crate::sql::memory_projection`]) when no daemon serves. Both lanes run
//! the rule's SQL verbatim and feed the same row-extraction and governance rules
//! (`ArmedArtifact::select_at`), so a query answers the same rows on every lane.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use policy::armed::{ArmedArtifact, ArmedRow, Mode, PageSource, parse_artifact};
use policy::{ArmedFault, PageRef, ScopeLayer};
use serde_json::{Value, json};

use crate::pins_lane::{CheckoutConnect, DaemonSession, HeldDaemon};
use crate::{Fail, Format};

/// The interval the armed plane reads: the artifact, the rule pages and the
/// query projection all come from disk, under `--staged` too.
const INTERVAL: &str = "worktree";

/// Maximum concurrent daemon connections used to fan out independent read-only
/// `rules/query` statements after the first sync has settled the SQL cache.
const MAX_DAEMON_SQL_WORKERS: usize = 4;

/// Maximum total attempts for a `sql_worktree` call when the daemon answers a
/// `retry`-class refusal other than `corpus_warming` (`lock_timeout`,
/// `workspace_busy`, `corpus_race`). Those refusals occur after the daemon has
/// already read the worktree, so only a few tries are made before falling back.
const WORKTREE_BUSY_TRIES: usize = 3;

/// Metadata probe sent on the primary daemon connection before fanning out
/// rule queries: warms and syncs `sql.duckdb` once and verifies that the
/// daemon's base-plane walk populated `_meridian_view.base_fold`.
const BASE_FOLD_PROBE_SQL: &str = "SELECT base_fold FROM _meridian_view";

/// What the armed plane found, before any path narrowing.
pub(crate) struct ArmedPlane {
    /// Never armed: no marker, so nothing here is law.
    never_armed: bool,
    /// The artifact rows, when the artifact parsed.
    rows: usize,
    /// Whole-artifact faults (missing, corrupt, zero rows) and red firing
    /// rows — every one a rule-level finding.
    faults: Vec<String>,
    /// One entry per firing query row.
    rules: Vec<QueryRule>,
}

/// Armed-plane preparation off disk before any corpus or daemon work runs.
pub(crate) enum Prepared {
    /// No armed query fires (never-armed, artifact fault, or zero query rows):
    /// the plane is complete without a corpus or daemon `sql`.
    Settled(ArmedPlane),
    /// At least one firing armed row carries a `rules/query` leg.
    NeedsQueries(PendingQueries),
}

/// Outcome of trying to evaluate [`PendingQueries`] through the resident daemon.
pub(crate) enum DaemonEval {
    /// The daemon already held the workspace and served every query on the
    /// entry-current `sql` door.
    Served(ArmedPlane),
    /// A daemon is running, but neither holds this workspace nor answers for
    /// it through another checkout of its repository: stay in-process without
    /// registering it in the daemon.
    NotHeld(PendingQueries),
    /// No daemon serves this workspace, or the daemon lacks the `sql` cap;
    /// caller falls back to the in-process `:memory:` projection and voices
    /// the degrade note.
    Unavailable(PendingQueries),
}

/// One firing query row waiting for a SQL backend (daemon `sql` or in-process
/// `:memory:` projection).
struct PendingQuery {
    /// Index of the firing row inside `PendingQueries::artifact.rows()`.
    row_index: usize,
    leg: Result<policy::QueryLeg, String>,
}

/// Verified armed artifact and its firing query legs, ready to evaluate on
/// either the resident daemon's `sql` door or an in-process snapshot.
pub(crate) struct PendingQueries {
    plane: ArmedPlane,
    artifact: ArmedArtifact,
    queries: Vec<PendingQuery>,
}

/// One armed query's answer.
struct QueryRule {
    id: String,
    page: String,
    mode: Mode,
    /// The rows this armed row governs, control excluded.
    rows: Vec<Finding>,
    /// The declared control and whether its row came back.
    control: Option<(String, bool)>,
    /// Why the query has no answer, when it has none.
    error: Option<String>,
}

/// One row a query returned.
struct Finding {
    path: String,
    detail: String,
}

/// The row-or-SQL-error answer of one armed rule query.
type QueryResult = Result<Vec<Finding>, String>;

/// Parsed body of one § A.11 daemon `sql` response.
enum DaemonSqlBody {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    QueryError(String),
}

/// Whether `path` lies under one of `paths` — all of them when none is given.
/// A path names itself and everything beneath it; the workspace root (`""`)
/// covers everything.
pub(crate) fn under(paths: &[String], path: &str) -> bool {
    paths.is_empty()
        || paths.iter().any(|p| {
            p.is_empty() || path == p || path.starts_with(&format!("{}/", p.trim_end_matches('/')))
        })
}

/// Verify the armed artifact and rule pages on disk without reading the corpus.
/// Returns [`Prepared::Settled`] when no query fires, or
/// [`Prepared::NeedsQueries`] with the verified query legs ready for either
/// the daemon `sql` door or an in-process projection.
pub(crate) fn prepare(root: &fs::WorkspaceRoot) -> Prepared {
    let mut plane = ArmedPlane {
        never_armed: false,
        rows: 0,
        faults: Vec::new(),
        rules: Vec::new(),
    };
    if !wire_serve::armed_disk::once_armed(root) {
        plane.never_armed = true;
        return Prepared::Settled(plane);
    }
    let path = || policy::armed::ARMED_RULES_PATH.to_owned();
    let Some(page) = wire_serve::armed_disk::read_artifact(root) else {
        plane
            .faults
            .push(ArmedFault::Missing { path: path() }.to_string());
        return Prepared::Settled(plane);
    };
    let artifact = match parse_artifact(&page) {
        Ok(artifact) => artifact,
        Err(corrupt) => {
            let fault = ArmedFault::Corrupt {
                path: path(),
                detail: corrupt.detail,
            };
            plane.faults.push(fault.to_string());
            return Prepared::Settled(plane);
        }
    };
    plane.rows = artifact.rows().len();
    if artifact.rows().is_empty() {
        plane
            .faults
            .push(ArmedFault::Disarmed { path: path() }.to_string());
        return Prepared::Settled(plane);
    }

    let pages = wire_serve::armed_disk::DiskPages::new(root);
    let verdict = artifact.verify(&pages);
    plane
        .faults
        .extend(verdict.red().iter().map(ToString::to_string));

    let all_rows = artifact.rows();
    let queries: Vec<PendingQuery> = verdict
        .firing()
        .iter()
        .filter_map(|row| {
            let leg = query_leg(row, &pages)?;
            let row_index = all_rows
                .iter()
                .position(|candidate| candidate == row)
                .expect("firing row comes from artifact.rows()");
            Some(PendingQuery { row_index, leg })
        })
        .collect();
    if queries.is_empty() {
        return Prepared::Settled(plane);
    }
    Prepared::NeedsQueries(PendingQueries {
        plane,
        artifact,
        queries,
    })
}

impl PendingQueries {
    /// Evaluate every firing query against one in-process `:memory:` projection.
    pub(crate) fn eval_in_process(
        mut self,
        root: &fs::WorkspaceRoot,
        docs: &model::Docs,
        domain: &fs::domain::Domain,
        fold: &str,
    ) -> ArmedPlane {
        let projection = project(root, docs, domain, fold);
        let rows = self.artifact.rows();
        for pending in self.queries {
            let row = &rows[pending.row_index];
            let rule = match (&projection, pending.leg) {
                (_, Err(error)) => error_rule(row, error),
                (Err(error), _) => error_rule(row, error.clone()),
                (Ok(conn), Ok(leg)) => {
                    let result = run(conn, leg.sql());
                    apply_query_result(&self.artifact, row, &leg, result)
                }
            };
            self.plane.rules.push(rule);
        }
        self.plane
    }

    /// Probe the running resident daemon (`list` → `hello` + `"sql"` cap) and
    /// evaluate every firing query through § A.11 on its default entry-current
    /// lane when the daemon already holds `workspace`.
    ///
    /// Returns [`DaemonEval::NotHeld`] when a running daemon does not hold
    /// `workspace` (never registering a throwaway worktree),
    /// [`DaemonEval::Unavailable`] when no daemon runs or it lacks the `sql`
    /// cap, and `Err` when a stopping daemon still holds the corpus on this
    /// host, `list` is lost, or a daemon that holds `workspace` refused or
    /// failed the exchange (CLI ladder § A.10).
    pub(crate) fn eval_via_daemon(
        self,
        workspace: &Path,
        format: Format,
    ) -> Result<DaemonEval, Fail> {
        match DaemonSession::connect_if_held(workspace, &["sql"])? {
            HeldDaemon::Held(session) => self
                .eval_via_session(session, workspace, format)
                .map(DaemonEval::Served),
            HeldDaemon::NotHeld(held) => {
                match DaemonSession::connect_to_checkout_of(workspace, &held, &["sql_worktree"]) {
                    CheckoutConnect::Connected(session, checkout) => {
                        Ok(self.eval_over_checkout(session, &checkout, workspace))
                    }
                    CheckoutConnect::Fallback(checkout, reason) => {
                        voice_worktree_fallback(&checkout, &reason);
                        Ok(DaemonEval::NotHeld(self))
                    }
                    CheckoutConnect::NoCheckout => Ok(DaemonEval::NotHeld(self)),
                }
            }
            HeldDaemon::Unavailable => Ok(DaemonEval::Unavailable(self)),
        }
    }

    /// Evaluate every firing query over `worktree` through `checkout`, a held
    /// checkout of the same repository (`wire-contract.md` § A.11.1).
    /// Retry-class refusals are waited out within their bound
    /// ([`DaemonSession::call_worktree`]); `over_limit` falls back silently to
    /// [`DaemonEval::NotHeld`], while a non-retry refusal, spent retry bound,
    /// held-store memory refusal, or lost exchange voices one stderr line
    /// naming the cause before falling back.
    fn eval_over_checkout(
        mut self,
        session: DaemonSession,
        checkout: &Path,
        worktree: &Path,
    ) -> DaemonEval {
        let phase = timing::phase("check.armed.daemon_sql_worktree");
        let answers = self.checkout_answers(session, checkout, worktree);
        phase.stop();
        let mut answers = match answers {
            Ok(Some(answers)) => answers.into_iter(),
            Ok(None) => return DaemonEval::NotHeld(self),
            Err(reason) => {
                voice_worktree_fallback(checkout, &reason);
                return DaemonEval::NotHeld(self);
            }
        };
        for pending in self.queries {
            let row = &self.artifact.rows()[pending.row_index];
            let rule = match pending.leg {
                Err(error) => error_rule(row, error),
                Ok(leg) => {
                    let result = match answers.next().expect("one answer per loaded query") {
                        DaemonSqlBody::QueryError(error) => Err(error),
                        DaemonSqlBody::Rows { columns, rows } => {
                            let refs: Vec<&str> = columns.iter().map(String::as_str).collect();
                            extract_findings(&refs, rows)
                        }
                    };
                    apply_query_result(&self.artifact, row, &leg, result)
                }
            };
            self.plane.rules.push(rule);
        }
        DaemonEval::Served(self.plane)
    }

    /// One `sql_worktree` exchange (retrying `retry`-class refusals within
    /// their bound): an answer per loaded query, in order, or `None` past the
    /// op's bound.
    fn checkout_answers(
        &self,
        mut session: DaemonSession,
        checkout: &Path,
        worktree: &Path,
    ) -> Result<Option<Vec<DaemonSqlBody>>, String> {
        let queries: Vec<&str> = self
            .queries
            .iter()
            .filter_map(|query| Some(query.leg.as_ref().ok()?.sql()))
            .collect();
        if queries.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let response = session
            .call_worktree(
                checkout,
                json!({
                    "op": "sql_worktree",
                    "worktree": worktree,
                    "queries": queries,
                }),
                WORKTREE_BUSY_TRIES,
            )
            .map_err(|error| error.to_string())?;
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            let refusal = response
                .get("error")
                .and_then(|e| serde_json::from_value::<wire::ErrorBody>(e.clone()).ok());
            return Err(refusal.map_or_else(
                || format!("a refusal this build cannot read: {response}"),
                |error| crate::engine::refusal_text(&error),
            ));
        }
        let body = response.get("body");
        let field = |key: &str| body.and_then(|body| body.get(key));
        if field("over_limit").and_then(Value::as_bool) == Some(true) {
            return Ok(None);
        }
        let answers = field("answers")
            .and_then(Value::as_array)
            .filter(|answers| answers.len() == queries.len())
            .ok_or("not one answer per query")?;
        let parsed = answers
            .iter()
            .map(|answer| parse_sql_rows(answer).map_err(|fail| fail.message))
            .collect::<Result<Vec<_>, _>>()?;
        // A held-store memory refusal returned inside `answers[].error` by an
        // older daemon is the daemon's own fault, never a finding on the
        // worktree: fall back like a wire refusal.
        for answer in &parsed {
            if let DaemonSqlBody::QueryError(err) = answer
                && view::store::is_memory_limit_message(err)
            {
                return Err(format!("the held sql store ran out of memory: {err}"));
            }
        }
        Ok(Some(parsed))
    }

    /// Evaluate every firing query over an already-greeted [`DaemonSession`]
    /// whose `hello` advertised the `sql` cap.
    pub(crate) fn eval_via_session(
        mut self,
        mut session: DaemonSession,
        workspace: &Path,
        format: Format,
    ) -> Result<ArmedPlane, Fail> {
        let phase = timing::phase("check.armed.daemon_sql");
        // Probe `_meridian_view.base_fold` first: this warms/syncs the daemon's
        // `SqlStore` once (so concurrent queries below hit a settled store) and
        // fails closed when the daemon could not walk the `.base` plane.
        let base_check = probe_daemon_base_plane(&mut session, workspace, format)?;
        if let Err(base_error) = base_check {
            let rows = self.artifact.rows();
            for pending in self.queries {
                let row = &rows[pending.row_index];
                let error = match pending.leg {
                    Err(load_err) => load_err,
                    Ok(_) => base_error.clone(),
                };
                self.plane.rules.push(error_rule(row, error));
            }
            phase.stop();
            return Ok(self.plane);
        }

        let sql_jobs: Vec<(usize, String)> = self
            .queries
            .iter()
            .enumerate()
            .filter_map(|(idx, q)| q.leg.as_ref().ok().map(|leg| (idx, leg.sql().to_owned())))
            .collect();

        let mut results: Vec<Option<QueryResult>> = (0..self.queries.len()).map(|_| None).collect();

        if sql_jobs.len() <= 1 {
            for (idx, sql) in sql_jobs {
                results[idx] = Some(run_daemon_sql(&mut session, workspace, format, &sql)?);
            }
        } else if let Err(err) =
            run_daemon_queries_parallel(session, workspace, format, &sql_jobs, &mut results)
        {
            phase.stop();
            return Err(err);
        }

        let rows = self.artifact.rows();
        for (idx, pending) in self.queries.into_iter().enumerate() {
            let row = &rows[pending.row_index];
            let rule = match pending.leg {
                Err(error) => error_rule(row, error),
                Ok(leg) => {
                    let result = results[idx].take().unwrap_or_else(|| {
                        Err("daemon query worker produced no result".to_owned())
                    });
                    apply_query_result(&self.artifact, row, &leg, result)
                }
            };
            self.plane.rules.push(rule);
        }
        phase.stop();
        Ok(self.plane)
    }
}

/// One stderr line explaining why a worktree check fell back from the daemon's
/// held checkout to an in-process corpus build.
fn voice_worktree_fallback(checkout: &Path, reason: &str) {
    eprintln!(
        "mrd: the daemon did not answer for this worktree through {}; its corpus is \
         built in this process: {}",
        checkout.display(),
        reason.lines().collect::<Vec<_>>().join(" ")
    );
}

/// Fan out independent read-only armed `sql` queries across up to
/// [`MAX_DAEMON_SQL_WORKERS`] daemon connections after the initial
/// `_meridian_view.base_fold` probe has synced `sql.duckdb`.
fn run_daemon_queries_parallel(
    primary_session: DaemonSession,
    workspace: &Path,
    format: Format,
    sql_jobs: &[(usize, String)],
    results: &mut [Option<QueryResult>],
) -> Result<(), Fail> {
    let worker_count = sql_jobs.len().min(MAX_DAEMON_SQL_WORKERS);
    let next_job = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results_lock = Mutex::new(results);
    let first_fail: Mutex<Option<Fail>> = Mutex::new(None);
    let socket = primary_session.socket.clone();
    let mut primary = Some(primary_session);

    std::thread::scope(|scope| {
        for worker in 0..worker_count {
            let mut worker_session = if worker == 0 {
                primary.take()
            } else {
                DaemonSession::connect_additional(&socket, workspace, &["sql"])
            };
            let Some(mut sess) = worker_session.take() else {
                continue;
            };
            let next_ref = &next_job;
            let failed_ref = &failed;
            let results_ref = &results_lock;
            let fail_ref = &first_fail;
            scope.spawn(move || {
                loop {
                    if failed_ref.load(Ordering::Acquire) {
                        break;
                    }
                    let job_idx = next_ref.fetch_add(1, Ordering::AcqRel);
                    let Some((rule_idx, sql)) = sql_jobs.get(job_idx) else {
                        break;
                    };
                    match run_daemon_sql(&mut sess, workspace, format, sql) {
                        Ok(answer) => {
                            if let Ok(mut guard) = results_ref.lock() {
                                guard[*rule_idx] = Some(answer);
                            }
                        }
                        Err(err) => {
                            failed_ref.store(true, Ordering::Release);
                            if let Ok(mut slot) = fail_ref.lock()
                                && slot.is_none()
                            {
                                *slot = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Some(err) = first_fail.into_inner().ok().flatten() {
        return Err(err);
    }
    Ok(())
}

/// Build an error-carrying [`QueryRule`] for a row whose page or backend failed.
fn error_rule(row: &ArmedRow, error: String) -> QueryRule {
    QueryRule {
        id: row.id().to_string(),
        page: row.page().to_owned(),
        mode: row.mode(),
        rows: Vec::new(),
        control: None,
        error: Some(error),
    }
}

/// Apply one query's rows/error to the rule's control check and governance
/// filter — shared identically by both the daemon `sql` lane and the in-process
/// `:memory:` lane.
fn apply_query_result(
    artifact: &ArmedArtifact,
    row: &ArmedRow,
    leg: &policy::QueryLeg,
    result: Result<Vec<Finding>, String>,
) -> QueryRule {
    let mut rule = QueryRule {
        id: row.id().to_string(),
        page: row.page().to_owned(),
        mode: row.mode(),
        rows: Vec::new(),
        control: leg.control().map(|c| (c.to_owned(), false)),
        error: None,
    };
    match result {
        Err(error) => rule.error = Some(error),
        Ok(found) => {
            for finding in found {
                if let Some((control, fired)) = &mut rule.control
                    && *control == finding.path
                {
                    *fired = true;
                } else if governs(artifact, row, &finding.path) {
                    rule.rows.push(finding);
                }
            }
        }
    }
    rule
}

/// The `body` of a daemon answer, or the refusal it carries.
fn daemon_body(response: &Value, workspace: &Path, format: Format) -> Result<Value, Fail> {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let Some(error) = response
            .get("error")
            .and_then(|e| serde_json::from_value::<wire::ErrorBody>(e.clone()).ok())
        else {
            return Err(Fail::tool(format!(
                "the resident daemon refused `sql` with a frame that is not the §8 envelope: \
                 {response}"
            )));
        };
        crate::engine::json_error_frame(format, workspace, &error);
        return Err(Fail::tool(crate::engine::refusal_text(&error)));
    }
    response.get("body").cloned().ok_or_else(|| {
        Fail::tool(format!(
            "the resident daemon answered `sql` with no body: {response}"
        ))
    })
}

/// Parse a daemon § A.11 `sql` response body, enforcing entry-current state
/// and optional `base_complete` honesty.
fn parse_daemon_sql_body(
    response: &Value,
    workspace: &Path,
    format: Format,
) -> Result<DaemonSqlBody, Fail> {
    let body = daemon_body(response, workspace, format)?;
    if let Some(error) = body.get("error").and_then(Value::as_str) {
        return Ok(DaemonSqlBody::QueryError(error.to_owned()));
    }
    // `mrd check` asks for the default entry-current § A.11 answer and must
    // never judge against a lagging snapshot. Only `FRESH_AT_SAMPLE` and
    // `STALE` certify entry currency (`docs/wire-contract.md` § A.11).
    let state = body.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "FRESH_AT_SAMPLE" | "STALE") {
        return Ok(DaemonSqlBody::QueryError(format!(
            "the resident daemon answered non-entry-current state `{state}`; check refuses to \
             judge rules against a non-entry-current snapshot"
        )));
    }
    if body.get("base_complete").and_then(Value::as_bool) == Some(false) {
        return Ok(DaemonSqlBody::QueryError(
            "cannot walk the base plane: the resident daemon reported an incomplete base walk"
                .to_owned(),
        ));
    }
    parse_sql_rows(&body)
}

/// One statement's columns and rows, or the SQL error it answered with.
fn parse_sql_rows(body: &Value) -> Result<DaemonSqlBody, Fail> {
    if let Some(error) = body.get("error").and_then(Value::as_str) {
        return Ok(DaemonSqlBody::QueryError(error.to_owned()));
    }
    let Some(col_arr) = body.get("columns").and_then(Value::as_array) else {
        return Err(Fail::tool(format!(
            "the resident daemon answered `sql` without columns: {body}"
        )));
    };
    let mut columns = Vec::with_capacity(col_arr.len());
    for col in col_arr {
        let Some(name) = col.get("name").and_then(Value::as_str) else {
            return Err(Fail::tool(format!(
                "the resident daemon answered `sql` with a malformed column: {col}"
            )));
        };
        columns.push(name.to_owned());
    }
    let Some(row_arr) = body.get("rows").and_then(Value::as_array) else {
        return Err(Fail::tool(format!(
            "the resident daemon answered `sql` without rows: {body}"
        )));
    };
    let mut rows = Vec::with_capacity(row_arr.len());
    for row in row_arr {
        let Some(cells) = row.as_array() else {
            return Err(Fail::tool(format!(
                "the resident daemon answered `sql` with a malformed row: {row}"
            )));
        };
        rows.push(cells.clone());
    }
    Ok(DaemonSqlBody::Rows { columns, rows })
}

/// Probe `_meridian_view.base_fold` through the daemon so a failed base walk
/// (`base_fold IS NULL` or `base_complete: false`) fails closed on every rule,
/// matching the in-process projection's guarantee.
fn probe_daemon_base_plane(
    session: &mut DaemonSession,
    workspace: &Path,
    format: Format,
) -> Result<Result<(), String>, Fail> {
    let response = session.call(
        workspace,
        json!({ "op": "sql", "query": BASE_FOLD_PROBE_SQL }),
    )?;
    match parse_daemon_sql_body(&response, workspace, format)? {
        DaemonSqlBody::QueryError(err) => Ok(Err(format!("cannot walk the base plane: {err}"))),
        DaemonSqlBody::Rows { rows, .. } => {
            let has_fold = rows
                .first()
                .and_then(|row| row.first())
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if has_fold {
                Ok(Ok(()))
            } else {
                Ok(Err(
                    "cannot walk the base plane: daemon projection carries no base_fold witness"
                        .to_owned(),
                ))
            }
        }
    }
}

/// Execute one armed rule's SQL verbatim through the daemon's § A.11 `sql`
/// door and project its rows onto [`Finding`].
fn run_daemon_sql(
    session: &mut DaemonSession,
    workspace: &Path,
    format: Format,
    sql: &str,
) -> Result<QueryResult, Fail> {
    let response = session.call(workspace, json!({ "op": "sql", "query": sql }))?;
    match parse_daemon_sql_body(&response, workspace, format)? {
        DaemonSqlBody::QueryError(err) => Ok(Err(err)),
        DaemonSqlBody::Rows { columns, rows } => {
            let refs: Vec<&str> = columns.iter().map(String::as_str).collect();
            Ok(extract_findings(&refs, rows))
        }
    }
}

/// The query leg of a firing row's page, or `None` when the page has none. The
/// row passed verification, so these are the attested bytes and they register;
/// a page that no longer loads answers the loader's refusal as the error.
fn query_leg(row: &ArmedRow, pages: &dyn PageSource) -> Option<Result<policy::QueryLeg, String>> {
    let bytes = match pages.read(row.page()) {
        Ok(bytes) => bytes,
        Err(e) => return Some(Err(format!("`{}` cannot be read: {e}", row.page()))),
    };
    let registration = policy::register_page(PageRef {
        layer: ScopeLayer::Workspace,
        page: row.page(),
        bytes: &bytes,
    })
    .ok()
    .flatten()?;
    if !registration.kinds().contains(&policy::RuleKind::Query) {
        return None;
    }
    Some(
        policy::load_rule(&registration, &bytes, policy::CheckLimits::default())
            .map_err(|e| e.to_string())
            .and_then(|rule| {
                rule.query()
                    .cloned()
                    .ok_or_else(|| "the page loaded with no query leg".to_owned())
            }),
    )
}

/// The one projection every query of this check runs against when no daemon
/// serves the workspace.
fn project(
    root: &fs::WorkspaceRoot,
    docs: &model::Docs,
    domain: &fs::domain::Domain,
    fold: &str,
) -> Result<duckdb::Connection, String> {
    let mounts =
        crate::walk_cmd::load_mounts_for(&crate::walk_cmd::link_addressed_roots(docs, None));
    // A query that reads the base plane must not read an empty one because the
    // walk failed: fail closed, every query of this check reports it.
    let base = fs::base::base_snapshot_under(root, domain)
        .map_err(|e| format!("cannot walk the base plane: {e}"))?;
    crate::sql::memory_projection(root, docs, domain, &mounts, fold, Some(&base))
}

/// Run one query and read its `path` / `detail` columns by name.
fn run(conn: &duckdb::Connection, sql: &str) -> Result<Vec<Finding>, String> {
    let (columns, rows) = view::store::run_query(conn, sql)?;
    let col_names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    extract_findings(&col_names, rows)
}

/// Project `(columns, rows)` from either SQL backend onto [`Finding`] by
/// reading `path` (required, non-null) and `detail` (optional) by column name.
fn extract_findings(columns: &[&str], rows: Vec<Vec<Value>>) -> Result<Vec<Finding>, String> {
    let index = |name: &str| columns.iter().position(|c| *c == name);
    let Some(path_at) = index("path") else {
        return Err(format!(
            "the query returns no `path` column (columns: {}) — a query rule names the page \
             breaking it in a column called `path`",
            columns.join(", ")
        ));
    };
    let detail_at = index("detail");
    rows.into_iter()
        .map(|row| {
            let path = match row.get(path_at) {
                Some(Value::String(path)) => path.clone(),
                Some(Value::Null) | None => {
                    return Err("the query returned a row whose `path` is null".to_owned());
                }
                Some(other) => other.to_string(),
            };
            let detail = match detail_at.and_then(|i| row.get(i)) {
                Some(Value::String(detail)) => detail.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            Ok(Finding { path, detail })
        })
        .collect()
}

/// Whether `row` is the armed row that governs `path` — the selection law,
/// never re-derived here.
fn governs(artifact: &ArmedArtifact, row: &ArmedRow, path: &str) -> bool {
    artifact.select_at(path).contains(&row)
}

impl ArmedPlane {
    /// The findings that fail the check, narrowed to `paths` where a finding
    /// has a path: rule-level findings count whatever the paths, because a
    /// rule that cannot run has no answer for any path.
    pub(crate) fn findings(&self, paths: &[String]) -> Vec<String> {
        let mut findings: Vec<String> = self.faults.iter().map(|f| one_line(f)).collect();
        for rule in &self.rules {
            if let Some(error) = &rule.error {
                findings.push(one_line(&format!(
                    "query `{}` ({}) could not run: {error}",
                    rule.id, rule.page
                )));
                continue;
            }
            if let Some((control, false)) = &rule.control {
                findings.push(format!(
                    "query `{}` did not report its control `{control}` — a rule whose planted \
                     breach goes unseen cannot be trusted to see a real one",
                    rule.id
                ));
            }
            let counted = rule.rows.iter().filter(|r| under(paths, &r.path)).count();
            if rule.mode == Mode::Block && counted > 0 {
                findings.push(format!("query `{}` (block): {counted} row(s)", rule.id));
            }
        }
        findings
    }

    /// The human lines: the artifact state, its faults, then each query and
    /// the rows under `paths`. `beside_staged` is whether the run printed a
    /// staged interval above these lines: the plane reads the worktree, and
    /// beside a staged block the `armed:` line says so, because a reader takes
    /// a `0 row(s)` printed under that block as a statement about the commit.
    pub(crate) fn render(&self, paths: &[String], beside_staged: bool) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        if self.never_armed {
            let _ = writeln!(out, "  armed: never armed — no rule is law here");
            return out;
        }
        let interval = if beside_staged {
            " — queries read the worktree, not the staged bytes"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "  armed: {} row(s) in {}{interval}",
            self.rows,
            policy::armed::ARMED_RULES_PATH
        );
        for fault in &self.faults {
            let _ = writeln!(out, "  armed: RED — {}", one_line(fault));
        }
        for rule in &self.rules {
            let shown: Vec<&Finding> = rule.rows.iter().filter(|r| under(paths, &r.path)).collect();
            let control = match &rule.control {
                None => String::new(),
                Some((path, true)) => format!(", control {path} fired"),
                Some((path, false)) => format!(", control {path} MISSING"),
            };
            match &rule.error {
                Some(error) => {
                    let _ = writeln!(
                        out,
                        "  query {} ({}): ERROR — {}",
                        rule.id,
                        rule.mode,
                        one_line(error)
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "  query {} ({}): {} row(s){control}",
                        rule.id,
                        rule.mode,
                        shown.len()
                    );
                }
            }
            for row in shown {
                if row.detail.is_empty() {
                    let _ = writeln!(out, "    {}", row.path);
                } else {
                    let _ = writeln!(out, "    {} — {}", row.path, one_line(&row.detail));
                }
            }
        }
        out
    }

    /// The `--json` members: `rules` and `armed_rows`.
    pub(crate) fn json(&self, paths: &[String]) -> (Value, Value) {
        let rules = self
            .rules
            .iter()
            .map(|rule| {
                json!({
                    "id": rule.id,
                    "page": rule.page,
                    "mode": rule.mode.as_str(),
                    "rows": rule
                        .rows
                        .iter()
                        .filter(|r| under(paths, &r.path))
                        .map(|r| json!({ "path": r.path, "detail": r.detail }))
                        .collect::<Vec<_>>(),
                    "control": rule
                        .control
                        .as_ref()
                        .map(|(path, fired)| json!({ "path": path, "fired": fired })),
                    "error": rule.error,
                })
            })
            .collect::<Vec<_>>();
        let armed = json!({
            "state": if self.never_armed { "never-armed" } else { "armed" },
            "rows": self.rows,
            "red": self.faults,
            // The bytes the plane read — the worktree, whatever interval the
            // pin plane was asked about.
            "interval": INTERVAL,
        });
        (Value::Array(rules), armed)
    }
}

/// A finding on one line: the refusal list numbers one finding per line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_daemon_sql_body_accepts_entry_current_and_refuses_lagging_states() {
        let ws = Path::new("/tmp/ws");
        for state in ["FRESH_AT_SAMPLE", "STALE"] {
            let resp = json!({
                "ok": true,
                "body": {
                    "state": state,
                    "columns": [{"name": "path", "type": "VARCHAR"}],
                    "rows": [["a.md"]],
                    "error": null,
                }
            });
            let DaemonSqlBody::Rows { columns, rows } =
                parse_daemon_sql_body(&resp, ws, Format::Human).expect("protocol ok")
            else {
                panic!("entry-current state `{state}` must be accepted");
            };
            assert_eq!(columns, vec!["path"]);
            assert_eq!(rows, vec![vec![json!("a.md")]]);
        }

        for lagging in ["SNAPSHOT", "STALE_SNAPSHOT", "LAGGING", "UNVERIFIED", ""] {
            let resp = json!({
                "ok": true,
                "body": {
                    "state": lagging,
                    "columns": [{"name": "path", "type": "VARCHAR"}],
                    "rows": [],
                    "error": null,
                }
            });
            let DaemonSqlBody::QueryError(err) =
                parse_daemon_sql_body(&resp, ws, Format::Human).expect("protocol ok")
            else {
                panic!("non-entry-current state `{lagging}` must fail closed");
            };
            assert!(err.contains("non-entry-current"), "{lagging}: {err}");
        }
    }

    #[test]
    fn parse_daemon_sql_body_fails_closed_on_incomplete_base_walk() {
        let ws = Path::new("/tmp/ws");
        let resp = json!({
            "ok": true,
            "body": {
                "state": "FRESH_AT_SAMPLE",
                "base_complete": false,
                "columns": [{"name": "path", "type": "VARCHAR"}],
                "rows": [],
                "error": null,
            }
        });
        let DaemonSqlBody::QueryError(err) =
            parse_daemon_sql_body(&resp, ws, Format::Human).expect("protocol ok")
        else {
            panic!("incomplete base walk must fail closed");
        };
        assert!(err.contains("cannot walk the base plane"), "{err}");
    }
}
