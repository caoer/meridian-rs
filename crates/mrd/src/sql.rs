//! `mrd sql <query>` — operator SQL over the corpus projection, under the
//! honest-tense freshness frame.
//!
//! # Lanes (the ladder, in order — ONE ladder for every caller since the
//! NO-SANDBOX ruling, 2026-08-14)
//! 1. **daemon route** — lifecycle-B wire residency; the daemon holds the
//!    file, so a held file is served warm instead of degraded around
//!    (`--rebuild` skips it: repair needs the file direct);
//! 2. **direct file**: the fingerprint-pinned append-only `sql.duckdb` cache
//!    in the workspace cache drawer ([`view::store`]) — open read-write when
//!    unheld, append the corpus delta, query through the always-rollback
//!    lane;
//! 3. **`:memory:`**: the ephemeral build, when no cache root resolves or the
//!    file is held/unusable. `--rebuild` never takes this rung: a repair verb
//!    that degrades exits 0 having rebuilt nothing, so a held or unusable file
//!    refuses (exit 2) naming the holder and the verb that WOULD rebuild.
//!
//! The old `wire-contract.md` §10.4 file-organ drop is knowingly superseded
//! for sql by the 2026-08-14 lifecycle-B ruling (`view::store` module docs).
//!
//! # DML contract
//! The contract is **writes nothing durable**, not read-only SQL. On the
//! cache lane every query runs `BEGIN → statement → ROLLBACK`: DML against
//! the `hist.*` tables executes and dies at call end; DML against a latest
//! view refuses through `DuckDB`'s own error, extended with the remedy
//! (ruling OQ1 — a deliberate parity change vs the ephemeral lane, where the
//! projection tables are base tables and DML dies with the process instead).
//!
//! # Order of operations (§Q3, buffered)
//! 1. fold `F0` + bring the projection to `F0` (cache append, or `:memory:`
//!    build);
//! 2. execute the query to completion, materialise all rows;
//! 3. sample `live` = a full-corpus disk fold ([`fs::domain_snapshot`]) last,
//!    so it post-dates the result;
//! 4. `FRESH_AT_SAMPLE` iff `as_of == live`, else `STALE`.
//!
//! # `--fresh`
//! Plain reads require entry currency. Only `--snapshot` permits earlier rows.
//! `--fresh` requires a corpus fold inside this call on every lane.
//! - **daemon route**: the daemon folds, appends the delta and answers in one
//!   short call (`wire-contract.md` § A.11, entry currency). `--fresh` takes
//!   that one answer and reports a `STALE` one as `FRESH_AT_ENTRY`. It does
//!   not re-ask: on a root written faster than one call no re-ask finds the
//!   corpus still, and the caller would get nothing.
//! - **local lanes**: the build between `F0` and the rows can run minutes, so
//!   a mid-build change gets one bounded retry, and `RACED` when the retry's
//!   window moved too.
//!
//! # Three-valued freshness (C3)
//! `live_source ∈ {fold, none}`, `stale ∈ {true, false, null}`. Only a real
//! post-result fold sets `stale = true|false`; a SQL error yields no rows to
//! certify, so it reports `live_source=none, stale=null` (`state=UNVERIFIED`).

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use view::store::{ColMeta, SqlStore};

use crate::resolve::resolve_runtime;
use crate::{Fail, current_dir};

/// The buffered top-level JSON document's schema version (OD9).
/// v2 (the NO-SANDBOX ruling): the `execution_profile` key is gone —
/// it existed only for the deleted profile split.
const JSON_SCHEMA_VERSION: u32 = 2;

// ---------------------------------------------------------------------------
// arguments
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Currency {
    Entry,
    Fresh,
    Snapshot,
}

/// The parsed `mrd sql` invocation.
struct SqlArgs {
    query: Option<String>,
    currency: Currency,
    json: bool,
    rebuild: bool,
    cwd: Option<PathBuf>,
    /// `--root NAME`: the projection workspace by canonical root name, from
    /// the machine mount table (rooted-refs-everywhere addendum:
    /// the runtime cwd should not be a factor). Mutually exclusive with
    /// `--cwd` — both select the workspace.
    root: Option<String>,
}

impl SqlArgs {
    fn parse(tail: &[String]) -> Result<Self, Fail> {
        let mut query: Option<String> = None;
        let mut fresh = false;
        let mut snapshot = false;
        let mut json = false;
        let mut rebuild = false;
        let mut cwd: Option<PathBuf> = None;
        let mut root: Option<String> = None;

        let mut i = 0;
        while i < tail.len() {
            let arg = tail[i].as_str();
            // `--` ends the flags: every later argument is positional, so a
            // query opening with a `--` SQL comment reaches the query slot.
            if arg == "--" {
                for rest in &tail[i + 1..] {
                    if query.is_some() {
                        return Err(Fail::tool(format!(
                            "unexpected argument: {rest} (the query is a single argument — quote it)"
                        )));
                    }
                    query = Some(rest.clone());
                }
                break;
            }
            // `--flag=value` split.
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) => (f, Some(v.to_owned())),
                None => (arg, None),
            };
            match flag {
                "--fresh" => fresh = true,
                "--snapshot" if inline.is_none() => snapshot = true,
                // `--verify` was the opt-in fold on the (dropped) published-view
                // path; the ephemeral build always folds, so accept-and-ignore
                // would lie. Refused as unknown below.
                "--json" => json = true,
                // The explicit rebuild verb (ruling OQ3) — delete the cache
                // file and cold-build at the live corpus; doubles as repair.
                "--rebuild" => rebuild = true,
                "--cwd" => {
                    let v = take_value(flag, inline, tail, &mut i)?;
                    cwd = Some(PathBuf::from(v));
                }
                "--root" => {
                    let v = take_value(flag, inline, tail, &mut i)?;
                    root = Some(v);
                }
                other if other.starts_with('-') => {
                    return Err(Fail::tool(format!(
                        "unknown flag: {other} (a query that starts with `-` goes after `--`)"
                    )));
                }
                _ if query.is_none() => query = Some(arg.to_owned()),
                _ => {
                    return Err(Fail::tool(format!(
                        "unexpected argument: {arg} (the query is a single argument — quote it)"
                    )));
                }
            }
            i += 1;
        }

        if query.is_none() && !rebuild {
            return Err(Fail::tool("mrd sql needs a <query> argument".to_owned()));
        }
        if root.is_some() && cwd.is_some() {
            return Err(Fail::tool(
                "--root and --cwd both select the projection workspace — pass one. \
                 --root NAME reads the machine mount table; --cwd PATH walks the \
                 resolution ladder from that directory."
                    .to_owned(),
            ));
        }
        let currency = match (fresh, snapshot) {
            (true, true) => {
                return Err(Fail::tool(
                    "--fresh and --snapshot are mutually exclusive".to_owned(),
                ));
            }
            (false, true) => Currency::Snapshot,
            (true, false) => Currency::Fresh,
            (false, false) => Currency::Entry,
        };
        Ok(SqlArgs {
            query,
            currency,
            json,
            rebuild,
            cwd,
            root,
        })
    }
}

/// Resolve a flag's value: the `=`-inline form, else the next argument.
fn take_value(
    flag: &str,
    inline: Option<String>,
    tail: &[String],
    i: &mut usize,
) -> Result<String, Fail> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    tail.get(*i)
        .cloned()
        .ok_or_else(|| Fail::tool(format!("{flag} needs a value")))
}

// ---------------------------------------------------------------------------
// the freshness frame
// ---------------------------------------------------------------------------

/// The three-valued freshness state a delivered `mrd sql` result carries (§Q3).
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryState {
    FreshAtSample,
    /// `--fresh` on the daemon route: the rows are the corpus as the daemon
    /// folded it when it accepted the call, and it has moved since.
    FreshAtEntry,
    Stale,
    Raced,
    Unverified,
    NoView,
}

impl QueryState {
    fn wire(self) -> &'static str {
        match self {
            QueryState::FreshAtSample => "FRESH_AT_SAMPLE",
            QueryState::FreshAtEntry => "FRESH_AT_ENTRY",
            QueryState::Stale => "STALE",
            QueryState::Raced => "RACED",
            QueryState::Unverified => "UNVERIFIED",
            QueryState::NoView => "NO_VIEW",
        }
    }
}

/// The provenance of the `live` value (§Q3 C3): `fold` (a real post-result fold
/// ran) or `none` (a SQL error left no rows to certify).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveSource {
    Fold,
    None,
}

impl LiveSource {
    fn wire(self) -> &'static str {
        match self {
            LiveSource::Fold => "fold",
            LiveSource::None => "none",
        }
    }
}

/// The `.base` plane's own tense (`base-projection.md` §6.3).
///
/// The frame carries TWO witnesses because their remedies differ: a caller who
/// just wrote markdown must not be told their Bases changed. So "the corpus
/// moved" and "the base plane moved" are different sentences, and the
/// unmeasured states are said out loud rather than rendered as silence —
/// §12.1's absence rule forecloses exactly that.
#[derive(Clone, PartialEq, Eq)]
enum BaseTense {
    /// The live re-walk matched the stamp.
    Matched,
    /// The live re-walk differs — the base plane moved.
    Moved,
    /// A walk failed, so nothing can be said about this plane.
    CannotSay,
    /// The build was handed no walk: "not measured", never "measured empty".
    NotWalked,
}

impl BaseTense {
    fn wire(&self) -> &'static str {
        match self {
            BaseTense::Matched => "matched",
            BaseTense::Moved => "moved",
            BaseTense::CannotSay => "cannot-say",
            BaseTense::NotWalked => "not-walked",
        }
    }
}

/// The buffered result + its freshness frame — the OD9 document, rendered to
/// human or JSON.
struct Frame {
    /// The `.base` plane's tense beside the md plane's (§6.3).
    base: BaseTense,
    as_of: Option<String>,
    live: Option<String>,
    live_source: LiveSource,
    stale: Option<bool>,
    state: QueryState,
    columns: Vec<ColMeta>,
    rows: Vec<Vec<Value>>,
    /// A SQL execution error (buffered into the OD9 doc), if any.
    error: Option<String>,
}

impl Frame {
    /// The empty `NO_VIEW` frame (§Q3 — loud, never empty-as-if-fresh).
    fn no_view(message: String) -> Self {
        Frame {
            as_of: None,
            live: None,
            live_source: LiveSource::None,
            stale: None,
            state: QueryState::NoView,
            // No corpus loaded means no walk was run either.
            base: BaseTense::NotWalked,
            columns: Vec::new(),
            rows: Vec::new(),
            error: Some(message),
        }
    }
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

/// Run `mrd sql <query> [--fresh | --snapshot] [--json] [--rebuild] [--cwd PATH]`.
///
/// # Errors
/// The cwd/workspace cannot be resolved, the view cannot be built, or (in human
/// mode) the SQL fails. A `NO_VIEW`/`STALE`/`UNVERIFIED` frame is a success, not
/// an error — the frame is the honest report.
pub(crate) fn run(tail: &[String]) -> Result<(), Fail> {
    let args = SqlArgs::parse(tail)?;
    // `--root NAME` selects the projection workspace by canonical root name
    // (rooted-refs-everywhere addendum): the mount table is the
    // whole authority, the cwd plays no part, and an unbound name refuses
    // enumerating what does bind — the rooted seam's own refusal family.
    let workspace = if let Some(name_raw) = &args.root {
        let name = addr::MountName::parse(name_raw)
            .map_err(|e| Fail::tool(format!("--root {name_raw}: {e}")))?;
        let rooted = crate::rooted::resolve_name(&name, name_raw, "No query ran.")
            .map_err(|e| Fail::tool(crate::engine::render_wire_error(&e)))?;
        rooted.workspace
    } else {
        // `--cwd PATH` is an explicit TREE argument, so it outranks
        // `MERIDIAN_WORKSPACE`; without it the ambient cwd leaves the override
        // answering exactly as before.
        let named = args.cwd.is_some();
        let cwd = match &args.cwd {
            Some(p) => p.clone(),
            None => current_dir()?,
        };
        let ladder_base = if named {
            workspace::Base::Named(&cwd)
        } else {
            workspace::Base::Cwd(&cwd)
        };
        resolve_runtime(ladder_base)
            .map_err(|e| {
                Fail::tool(format!(
                    "cannot resolve workspace for {}: {e}",
                    cwd.display()
                ))
            })?
            .workspace
    };

    // Ladder rung 1: the resident daemon answers first for EVERY caller —
    // lifecycle B makes it the cache file's single owner, so a held file is
    // served warm instead of degraded around. One execution path (the
    // NO-SANDBOX ruling, 2026-08-14); only `--rebuild` goes direct, because
    // repair needs the file itself.
    if !args.rebuild
        && let Some(frame) = daemon_route(&workspace, &args)
    {
        return emit(&args, &frame);
    }

    let loaded = match load_corpus(&workspace) {
        Ok(loaded) => loaded,
        Err(msg) => return emit(&args, &Frame::no_view(msg)),
    };
    let mut lane = open_lane(&loaded.root.0, args.rebuild)?;

    let Some(_) = &args.query else {
        // `--rebuild` alone: cold-build the cache and report; no query to run.
        return rebuild_only(&mut lane, &loaded);
    };

    let frame = query_frame(&args, &loaded, &mut lane)?;
    emit(&args, &frame)
}

/// One `--rebuild`-without-query invocation: sync the fresh file cold, speak
/// the receipt. On the `:memory:` lane there is no file to rebuild — refuse
/// loud instead of pretending.
fn rebuild_only(lane: &mut Lane, loaded: &Loaded) -> Result<(), Fail> {
    match lane {
        Lane::Cache(store) => {
            let counts = sync_store(store, loaded)?;
            let (generation, docs) = counts.map_or((0, 0), |c| (c.generation, c.added));
            println!(
                "rebuilt {} at {} (gen {generation}, {docs} docs)",
                store.file().display(),
                loaded.f0
            );
            Ok(())
        }
        Lane::Memory => Err(Fail::tool(
            "no cache file to rebuild (no cache root resolves here — the :memory: lane has nothing on disk)"
                .to_owned(),
        )),
    }
}

// ---------------------------------------------------------------------------
// ladder rung 1: the resident daemon (§ A.11)
// ---------------------------------------------------------------------------

/// One NDJSON exchange on an open daemon stream, under the wedge discipline
/// ([`registry::wedge`]): the read ticks and each tick probes `socket` for
/// liveness, so a daemon that accepts the frame and never answers ends this
/// call instead of parking the process (card
/// `registry-client-read-timeout-absent`). `Err` carries the words for why
/// the exchange did not complete.
fn daemon_call(
    writer: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    socket: &Path,
    request: &Value,
) -> Result<Value, String> {
    let mut line = request.to_string();
    line.push('\n');
    // Disciplined on BOTH halves: a bare `write_all` on a bound socket gives up
    // after one tick, abandoning a live daemon mid-frame over a 2 s stall.
    registry::wedge::write_all(writer, socket, registry::wedge::WEDGE_CAP, line.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut response = String::new();
    registry::wedge::read_line(reader, socket, registry::wedge::WEDGE_CAP, &mut response)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&response).map_err(|e| {
        if response.is_empty() {
            // Its exit closes the connection: the death is seen here, at once.
            "the daemon closed the connection without answering — it died mid-request or \
             dropped this call"
                .to_owned()
        } else {
            format!("the daemon's answer is not JSON: {e}")
        }
    })
}

/// Ask the resident daemon (§ A.11). `None` = no daemon serves this
/// workspace — no socket, or one no running daemon is behind, `hello` refuses
/// the workspace, or the engine predates the `sql` cap — and the caller falls
/// down the ladder. A daemon that accepted the connection holds the drawer, so
/// a lower rung would build the whole corpus in-process beside it: an exchange
/// with it that does not complete answers [`daemon_lost`] instead, and a socket
/// that refuses while its daemon still runs answers [`daemon_stopping`]. Under
/// `--fresh` a STALE answer is `FRESH_AT_ENTRY`: the daemon folded the corpus
/// after it accepted this call and answered at the generation standing on
/// that fold (§ A.11, entry currency), so the one answer is the freshest
/// there is.
fn daemon_route(workspace: &Path, args: &SqlArgs) -> Option<Frame> {
    let client = registry::Client::from_default().ok()?;
    daemon_route_at(client.socket_path(), workspace, args)
}

const OOM_RETRY_DELAY: Duration = Duration::from_secs(2);

/// [`daemon_route`] against the daemon at `socket`.
fn daemon_route_at(socket: &Path, workspace: &Path, args: &SqlArgs) -> Option<Frame> {
    daemon_route_at_with_retry_delay(socket, workspace, args, OOM_RETRY_DELAY)
}

fn daemon_route_at_with_retry_delay(
    socket: &Path,
    workspace: &Path,
    args: &SqlArgs,
    retry_delay: Duration,
) -> Option<Frame> {
    let frame = daemon_route_once(socket, workspace, args)?;
    let is_oom = frame.state == QueryState::Unverified
        && frame
            .error
            .as_deref()
            .is_some_and(|e| e.trim_start().starts_with("Out of Memory Error:"));
    if !is_oom {
        return Some(frame);
    }
    std::thread::sleep(retry_delay);
    Some(daemon_route_once(socket, workspace, args).unwrap_or(frame))
}

fn daemon_route_once(socket: &Path, workspace: &Path, args: &SqlArgs) -> Option<Frame> {
    let query = args.query.as_deref()?;
    let workspace = workspace.to_str()?;
    let stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(e) => return daemon_stopping(socket, &e),
    };
    // Before the clone: socket-level, so both halves inherit the discipline.
    let mut writer = match registry::wedge::bind(&stream).and_then(|()| stream.try_clone()) {
        Ok(writer) => writer,
        Err(e) => return Some(daemon_lost(&e.to_string())),
    };
    let mut reader = BufReader::new(stream);

    let hello = json!({"op": "hello", "proto": 1, "contract": "v3", "workspace": workspace});
    let hello = match daemon_call(&mut writer, &mut reader, socket, &hello) {
        Ok(hello) => hello,
        Err(cause) => return Some(daemon_lost(&cause)),
    };
    if hello.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    let caps = hello.get("body")?.get("caps")?.as_array()?;
    if !caps.iter().any(|c| c.as_str() == Some("sql")) {
        // The resident engine predates § A.11 — fall down the ladder (the
        // file is then also unheld by a sql owner, so direct-open can win).
        return None;
    }

    let mut ask = json!({"id": 1, "op": "sql", "query": query});
    if args.currency == Currency::Snapshot && caps.iter().any(|c| c == "sql.snapshot.settled") {
        ask["snapshot"] = Value::Bool(true);
    }
    let mut frame = match daemon_call(&mut writer, &mut reader, socket, &ask) {
        Ok(response) => daemon_sql_frame(&response)?,
        Err(cause) => return Some(daemon_lost(&cause)),
    };
    if args.currency == Currency::Fresh && frame.state == QueryState::Stale {
        frame.state = QueryState::FreshAtEntry;
    }
    Some(frame)
}

/// The `NO_VIEW` for a daemon that accepted the connection and did not
/// complete the exchange (wire-contract § A.11, the CLI ladder). It holds the
/// drawer, so the only rung left would be a `:memory:` build of the whole
/// corpus, and every caller waiting on the same slow daemon would build one.
fn daemon_lost(cause: &str) -> Frame {
    Frame::no_view(format!(
        "the resident daemon accepted this call and did not complete it ({cause}); \
         the corpus is not built in-process beside it — retry"
    ))
}

/// The `NO_VIEW` for a socket that refused the connection while its pidfile
/// names a running `mrd` (wire-contract § A.11, the CLI ladder): a daemon in
/// its stop closes its listener first and holds the drawer until its checkpoint
/// save ends, so the lower rungs would build the whole corpus beside it, as in
/// [`daemon_lost`]. `None` for every other connect failure — no socket file, or
/// a refused one left by a daemon gone without cleanup — so the lower rungs
/// serve.
fn daemon_stopping(socket: &Path, error: &std::io::Error) -> Option<Frame> {
    if error.kind() != std::io::ErrorKind::ConnectionRefused {
        return None;
    }
    let pid = running_daemon_pid(&socket.with_extension("pid"))?;
    Some(Frame::no_view(format!(
        "the resident daemon (pid {pid}) refused this call: its socket is closed while the \
         process still runs, most often finishing a stop that still holds the drawer; the \
         corpus is not built in-process beside it — retry"
    )))
}

/// The pid in `pidfile` when that process is running and, on Linux, runs an
/// `mrd` executable — a pid recycled by another program after a crash is not
/// the daemon.
pub(crate) fn running_daemon_pid(pidfile: &Path) -> Option<libc::pid_t> {
    let pid: libc::pid_t = std::fs::read_to_string(pidfile).ok()?.trim().parse().ok()?;
    if pid <= 0 {
        return None;
    }
    // SAFETY: signal 0 delivers nothing; `kill` only reports whether `pid`
    // exists and may be signalled by this user.
    if unsafe { libc::kill(pid, 0) } != 0 || !runs_mrd(pid) {
        return None;
    }
    Some(pid)
}

/// Does `pid` run an executable named like `mrd` (`mrd`, `mrd (deleted)` after
/// an upgrade, a wrapper's `.mrd-wrapped`)? An unreadable link does not
/// overrule a live `kill` answer.
#[cfg(target_os = "linux")]
fn runs_mrd(pid: libc::pid_t) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).map_or(true, |exe| {
        exe.file_name()
            .is_some_and(|name| name.to_string_lossy().contains("mrd"))
    })
}

/// No `/proc` to read: a running pid is taken as the daemon.
#[cfg(not(target_os = "linux"))]
fn runs_mrd(_pid: libc::pid_t) -> bool {
    true
}

/// Dispatch on recovery, including a code a newer daemon introduced. A retry
/// refusal is a loud `NO_VIEW` result, not permission to build another engine.
fn daemon_retry_frame(response: &Value) -> Option<Frame> {
    if response.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    let error = response.get("error")?;
    if error.get("recovery")?.as_str()? != "retry" {
        return None;
    }
    let code = error.get("code").and_then(Value::as_str).unwrap_or("retry");
    let reason = error
        .get("message")
        .or_else(|| error.get("cause"))
        .and_then(Value::as_str)
        .unwrap_or("transient daemon refusal; retry");
    Some(Frame::no_view(format!("{code}: {reason}")))
}

/// Project one § A.11 response onto the OD9 frame. Retry refusals are loud
/// unavailable-view results; other initial faults keep the legacy fallback.
fn daemon_sql_frame(response: &Value) -> Option<Frame> {
    if let Some(frame) = daemon_retry_frame(response) {
        return Some(frame);
    }
    if response.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    let body = response.get("body")?;
    let as_of = body.get("as_of_fingerprint")?.as_str()?.to_owned();
    let live = body.get("live").and_then(Value::as_str).map(str::to_owned);
    let error = body.get("error").and_then(Value::as_str).map(str::to_owned);
    let state = match body.get("state")?.as_str()? {
        "FRESH_AT_SAMPLE" => QueryState::FreshAtSample,
        "STALE" => QueryState::Stale,
        _ => QueryState::Unverified,
    };
    let columns = body
        .get("columns")?
        .as_array()?
        .iter()
        .filter_map(|c| {
            Some(ColMeta {
                name: c.get("name")?.as_str()?.to_owned(),
                ty: c.get("type")?.as_str()?.to_owned(),
            })
        })
        .collect();
    let rows = body
        .get("rows")?
        .as_array()?
        .iter()
        .filter_map(|r| r.as_array().cloned())
        .collect();
    Some(Frame {
        as_of: Some(as_of),
        live,
        live_source: if state == QueryState::Unverified {
            LiveSource::None
        } else {
            LiveSource::Fold
        },
        stale: match state {
            QueryState::FreshAtSample => Some(false),
            QueryState::Stale | QueryState::Raced | QueryState::FreshAtEntry => Some(true),
            _ => None,
        },
        state,
        // The daemon serves its own frame; until § A.11 carries the base
        // tense, this route cannot say what it did not receive.
        base: BaseTense::CannotSay,
        columns,
        rows,
        error,
    })
}

// ---------------------------------------------------------------------------
// corpus load — shared by both lanes
// ---------------------------------------------------------------------------

/// The parsed corpus + everything a projection needs, loaded once per attempt.
struct Loaded {
    root: fs::WorkspaceRoot,
    f0: String,
    docs: model::Docs,
    mounts: crate::walk_cmd::Mounts,
    domain: fs::domain::Domain,
    /// The `.base` walk this attempt was taken under (`base-projection.md`
    /// §3/§6.2), or the error that refused it — the base plane then says
    /// **cannot say**, never "empty" (§6.3).
    base: Result<fs::base::BaseSnapshot, String>,
}

/// The projection inputs a `.base` walk contributes, in the shape `view`
/// takes. Held beside [`Loaded`] because the members must outlive the borrow.
fn base_walk(loaded: &Loaded) -> Option<(Vec<view::BaseMember>, String)> {
    let snapshot = loaded.base.as_ref().ok()?;
    let members = snapshot
        .members
        .iter()
        .map(|m| view::BaseMember {
            path: m.path.clone(),
            bytes: m.bytes.clone(),
        })
        .collect();
    Some((members, snapshot.fold.clone()))
}

/// Load the corpus for one attempt; an `Err` is the `NO_VIEW` message (a
/// genuinely absent/unreadable corpus — loud, never empty-as-if-fresh).
fn load_corpus(workspace: &Path) -> Result<Loaded, String> {
    let canonical = workspace::canonicalize(workspace)
        .map_err(|e| format!("cannot resolve workspace {}: {e}", workspace.display()))?;
    let root = fs::WorkspaceRoot(canonical);
    crate::build_gate::enter();
    // F0 is the stamp: `fold_live` folds the same way, so F0 vs F_now can only
    // differ when the corpus moved.
    let (files, f0) =
        fs::domain_snapshot(&root).map_err(|e| format!("cannot read the corpus: {e}"))?;
    let (_index, docs, unserved) = fs::build_corpus(files);
    crate::voice_unserved(&unserved);
    crate::voice_excluded(&root, &docs);
    // The projection is built with mount authority, from the same loader the
    // pin and link planes use; without it a cross-vault link projects as
    // dangling. Corpora narrow to the roots ambient wikilink/embed targets
    // name; the MountSet stays whole.
    let mounts =
        crate::walk_cmd::load_mounts_for(&crate::walk_cmd::link_addressed_roots(&docs, None));
    // The same filter this snapshot was taken under, so any face reading the
    // corpus tells an excluded path from a missing one (§12.1 verdict plane).
    let domain =
        fs::domain::Domain::load(&root).map_err(|e| format!("cannot read the hash domain: {e}"))?;
    // The base plane's own walk, under the SAME domain (§3: the hash domain's
    // rules with the floor swapped). A failed walk is not a failed load — the
    // md plane still answers, and the frame says the base plane cannot speak.
    let base = fs::base::base_snapshot_under(&root, &domain)
        .map_err(|e| format!("cannot walk the base plane: {e}"));
    Ok(Loaded {
        root,
        f0: f0.0,
        docs,
        mounts,
        domain,
        base,
    })
}

// ---------------------------------------------------------------------------
// the two lanes
// ---------------------------------------------------------------------------

/// Which projection answers this invocation (module docs § Lanes).
enum Lane {
    /// The drawer's `sql.duckdb`, open read-write — this process appends.
    Cache(Box<SqlStore>),
    /// The ephemeral `:memory:` build.
    Memory,
}

/// Resolve the lane for `canonical`: the drawer file when a cache root
/// resolves and the file opens (held/unusable degrades, voiced), else
/// `:memory:`.
///
/// `--rebuild` does NOT degrade. It is the repair verb: falling to `:memory:`
/// would answer the query and exit 0 with the drawer untouched — a success
/// that did nothing, and the caller then measures the OLD drawer believing it
/// rebuilt. A held or unusable file refuses instead ([`rebuild_blocked`]).
///
/// # Errors
/// `--rebuild` could not recreate the file — most often the resident daemon
/// holds it (lifecycle B makes the daemon the file's single owner).
fn open_lane(canonical: &Path, rebuild: bool) -> Result<Lane, Fail> {
    let drawer = cache::CacheDrawer::open(canonical);
    let Some(dir) = drawer.dir() else {
        return Ok(Lane::Memory);
    };
    // The sentinel is gc bookkeeping; its failure must not cost the answer.
    // Registration adopts an existing sentinel without touching its last use,
    // so the use is stamped here, or the age sweep reaps a drawer in use.
    let _ = drawer.register();
    let _ = cache::try_stamp_last_use(dir);
    let file = dir.join(view::store::SQL_CACHE_FILENAME);
    let opened = if rebuild {
        SqlStore::rebuild(&file)
    } else {
        SqlStore::open(&file)
    };
    match opened {
        Ok(store) => Ok(Lane::Cache(Box::new(store))),
        Err(e) if rebuild => Err(rebuild_blocked(&file, canonical, &e)),
        Err(e) => {
            eprintln!("mrd sql: cache file unavailable ({e}); answering from :memory:");
            Ok(Lane::Memory)
        }
    }
}

/// The `--rebuild` refusal (exit 2): what did not happen, who is in the way,
/// and the verb that WOULD rebuild. The wire carries no rebuild op, so the
/// remedy is the daemon-entry drop the wire DOES carry (`mrd unregister`,
/// admin op `unregister`), which takes the drawer with it — the next `mrd sql`
/// cold-builds. `DuckDB`'s own lock message names the holding binary and PID,
/// so it rides verbatim rather than being re-derived here.
fn rebuild_blocked(file: &Path, workspace: &Path, e: &view::ViewError) -> Fail {
    let file = file.display();
    if e.is_held() {
        return Fail::tool(format!(
            "cannot rebuild {file}: the drawer is HELD by another process — nothing was rebuilt.\n  \
             {e}\n  \
             The resident daemon owns this drawer while it serves the workspace (lifecycle B).\n  \
             To rebuild it, drop the daemon entry and the drawer, then query: \
             mrd unregister {ws} && mrd sql --rebuild <query>\n  \
             (or stop that process and re-run this command).",
            ws = workspace.display(),
        ));
    }
    Fail::tool(format!("cannot rebuild {file}: {e} — nothing was rebuilt."))
}

/// Bring `store` to the loaded corpus state (one append transaction, or a
/// no-op at the pinned fingerprint).
fn sync_store(
    store: &mut SqlStore,
    loaded: &Loaded,
) -> Result<Option<view::store::AppendCounts>, Fail> {
    let corpus = loaded
        .mounts
        .rooted(&loaded.docs, &loaded.domain, &loaded.root);
    let probe = fs::domain::LinkTargetProbe::new(&loaded.root, &loaded.domain);
    let exclusion = |target: &str| {
        probe
            .resolution(target)
            .map(|(p, why)| (p, why.word().to_owned()))
    };
    let walk = base_walk(loaded);
    let base = walk
        .as_ref()
        .map(|(members, fold)| view::BaseWalk { members, fold });
    store
        .sync(
            &loaded.docs,
            &corpus,
            Some(loaded.mounts.set()),
            Some(&exclusion),
            &loaded.f0,
            base.as_ref(),
        )
        .map_err(|e| Fail::tool(format!("cannot append to the sql cache: {e}")))
}

/// One projection + query at the loaded corpus state, on whichever lane.
struct Attempt {
    as_of: String,
    columns: Vec<ColMeta>,
    rows: Vec<Vec<Value>>,
    error: Option<String>,
}

fn attempt(args: &SqlArgs, loaded: &Loaded, lane: &mut Lane) -> Result<Attempt, Fail> {
    let query = args.query.as_deref().unwrap_or_default();
    match lane {
        Lane::Cache(store) => {
            sync_store(store, loaded)?;
            let result = store
                .query(query)
                .map_err(|e| Fail::tool(format!("cannot query the sql cache: {e}")))?;
            let (columns, rows, error) = match result {
                Ok((c, r)) => (c, r, None),
                Err(msg) => (Vec::new(), Vec::new(), Some(msg)),
            };
            Ok(Attempt {
                as_of: loaded.f0.clone(),
                columns,
                rows,
                error,
            })
        }
        Lane::Memory => {
            let conn = memory_projection(
                &loaded.root,
                &loaded.docs,
                &loaded.domain,
                &loaded.mounts,
                &loaded.f0,
                loaded.base.as_ref().ok(),
            )
            .map_err(Fail::tool)?;
            let as_of = read_as_of(&conn)?;
            let (columns, rows, error) = match view::store::run_query(&conn, query) {
                Ok((c, r)) => (c, r, None),
                Err(msg) => (Vec::new(), Vec::new(), Some(msg)),
            };
            Ok(Attempt {
                as_of,
                columns,
                rows,
                error,
            })
        }
    }
}

/// The `:memory:` projection of one corpus — the memory lane's build, and the
/// one `mrd check` runs its armed queries against (armed-plane Part A3), so a
/// query answers the same rows on both verbs. Mount authority, the link-target
/// exclusion probe and the base plane all ride in, exactly as on this lane.
///
/// # Errors
/// The build, the spill containment or the extension gate failed — the
/// message names which.
pub(crate) fn memory_projection(
    root: &fs::WorkspaceRoot,
    docs: &model::Docs,
    domain: &fs::domain::Domain,
    mounts: &crate::walk_cmd::Mounts,
    f0: &str,
    base: Option<&fs::base::BaseSnapshot>,
) -> Result<duckdb::Connection, String> {
    let corpus = mounts.rooted(docs, domain, root);
    let probe = fs::domain::LinkTargetProbe::new(root, domain);
    let exclusion = |target: &str| {
        probe
            .resolution(target)
            .map(|(p, why)| (p, why.word().to_owned()))
    };
    let members: Option<Vec<view::BaseMember>> = base.map(|snapshot| {
        snapshot
            .members
            .iter()
            .map(|m| view::BaseMember {
                path: m.path.clone(),
                bytes: m.bytes.clone(),
            })
            .collect()
    });
    let walk = members
        .as_ref()
        .zip(base)
        .map(|(members, snapshot)| view::BaseWalk {
            members,
            fold: &snapshot.fold,
        });
    let conn = view::build_memory_rooted(
        docs,
        &corpus,
        mounts.set(),
        f0,
        Some(&exclusion),
        walk.as_ref(),
    )
    .map_err(|e| format!("cannot build the view: {e}"))?;
    // No drawer on this lane: the env temp root is the absolute spill home
    // (card sql-spill-config-lockout — the default was `.tmp` RELATIVE to the
    // shell cwd).
    view::store::apply_spill_containment(&conn, &std::env::temp_dir().join("mrd-sql-spill"))
        .map_err(|e| format!("cannot apply the spill containment: {e}"))?;
    // Same door as the drawer lane (card sql-extension-ddl-escapes-rollback-lane):
    // this build has no file to leak into, but the contract a caller reads is ONE
    // contract — an extension that loads here and refuses there would make the
    // lane, not the statement, decide what "ephemeral" means. All THREE
    // caller-SQL doors take it: here, `SqlStore::open`/`recreate`, and
    // `registry::mw_sql`'s middleware projection. No exemptions.
    view::store::apply_extension_gate(&conn)
        .map_err(|e| format!("cannot apply the extension gate: {e}"))?;
    Ok(conn)
}

/// The §Q3 order-of-operations over the chosen lane, with the `--fresh`
/// bounded retry.
fn query_frame(args: &SqlArgs, loaded: &Loaded, lane: &mut Lane) -> Result<Frame, Fail> {
    let built = attempt(args, loaded, lane)?;
    let Attempt {
        as_of,
        columns,
        rows,
        error,
    } = built;

    // A SQL error yields no rows to certify — report UNVERIFIED with the error.
    if let Some(error) = error {
        return Ok(Frame {
            as_of: Some(as_of),
            live: None,
            live_source: LiveSource::None,
            stale: None,
            state: QueryState::Unverified,
            // The query failed, so no plane was sampled at all.
            base: BaseTense::CannotSay,
            columns,
            rows,
            error: Some(error),
        });
    }

    test_fold_race_hook();
    let f_now = fold_live(&loaded.root.0)?;
    // Both planes are sampled AFTER the rows, so each post-dates the result.
    let base = base_tense(loaded);
    if as_of == f_now {
        return Ok(frame(
            as_of,
            f_now,
            columns,
            rows,
            QueryState::FreshAtSample,
            base,
        ));
    }

    // A mid-build change: `--fresh` gets one bounded retry; the default
    // reports STALE at the F0 build.
    if args.currency == Currency::Fresh {
        let reloaded = match load_corpus(&loaded.root.0) {
            Ok(l) => l,
            Err(msg) => return Ok(Frame::no_view(msg)),
        };
        let retry = attempt(args, &reloaded, lane)?;
        if retry.error.is_none() {
            test_fold_race_hook();
            let f_now2 = fold_live(&reloaded.root.0)?;
            let state = if retry.as_of == f_now2 {
                QueryState::FreshAtSample
            } else {
                QueryState::Raced
            };
            let base = base_tense(&reloaded);
            return Ok(frame(
                retry.as_of,
                f_now2,
                retry.columns,
                retry.rows,
                state,
                base,
            ));
        }
    }

    Ok(frame(as_of, f_now, columns, rows, QueryState::Stale, base))
}

/// Assemble a folded frame (always `live_source=fold`).
#[allow(clippy::similar_names)] // `stale` and `state` are both design vocabulary
fn frame(
    as_of: String,
    live: String,
    columns: Vec<ColMeta>,
    rows: Vec<Vec<Value>>,
    state: QueryState,
    base: BaseTense,
) -> Frame {
    let stale = Some(as_of != live);
    Frame {
        as_of: Some(as_of),
        live: Some(live),
        live_source: LiveSource::Fold,
        stale,
        state,
        base,
        columns,
        rows,
        error: None,
    }
}

/// The base plane's tense at the post-result sample (`base-projection.md`
/// §6.3): re-walk the members and compare against the fold the build was
/// stamped with.
///
/// Its cells are the spec's, and none of them is silence: a build handed no
/// walk says **not walked** (never "measured empty"), a walk that fails says
/// **cannot say**, and only a completed re-walk answers matched or moved.
fn base_tense(loaded: &Loaded) -> BaseTense {
    let Ok(stamped) = &loaded.base else {
        return BaseTense::NotWalked;
    };
    match fs::base::base_snapshot_under(&loaded.root, &loaded.domain) {
        Ok(live) if live.fold == stamped.fold => BaseTense::Matched,
        Ok(_) => BaseTense::Moved,
        Err(_) => BaseTense::CannotSay,
    }
}

// ---------------------------------------------------------------------------
// shared: read the stamp, fold live, the race hook
// ---------------------------------------------------------------------------

/// Read the authoritative `as_of` from the built view's `_meridian_view` stamp
/// (§Q3).
fn read_as_of(conn: &duckdb::Connection) -> Result<String, Fail> {
    conn.query_row("SELECT as_of_fingerprint FROM _meridian_view", [], |r| {
        r.get::<_, String>(0)
    })
    .map_err(|e| Fail::tool(format!("cannot read the view's _meridian_view stamp: {e}")))
}

/// Determinism hook for the STALE/RACED e2e gates: the §Q3 window (build →
/// post-result fold) is intra-process, so a test driving the real binary
/// cannot land a corpus mutation inside it from outside. When
/// `MRD_SQL_TEST_MUTATE` names a file, append one line to it before each
/// post-result fold — each fire moves the corpus, so the fold can never match
/// the build's `as_of`. Unset (production), this is a no-op env read.
fn test_fold_race_hook() {
    use std::io::Write as _;
    let Ok(path) = std::env::var("MRD_SQL_TEST_MUTATE") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "moved");
    }
}

/// Sample `live` = a full-corpus disk fold (§Q3 step 5, `fs::domain_snapshot`).
fn fold_live(workspace: &Path) -> Result<String, Fail> {
    let canonical = workspace::canonicalize(workspace).map_err(|e| {
        Fail::tool(format!(
            "cannot resolve workspace {}: {e}",
            workspace.display()
        ))
    })?;
    let root = fs::WorkspaceRoot(canonical);
    crate::build_gate::enter();
    let (_files, fingerprint) = fs::domain_snapshot(&root)
        .map_err(|e| Fail::tool(format!("cannot fold the corpus for live: {e}")))?;
    Ok(fingerprint.0)
}

// ---------------------------------------------------------------------------
// output
// ---------------------------------------------------------------------------

/// Emit the frame: one buffered JSON document under `--json` (OD9), else a human
/// table with the freshness banner. A SQL error is a tool failure (exit 2) in
/// both modes: under `--json` the document carrying it in `error` is printed
/// first, so a caller reading the body and a caller reading the exit code see
/// the same failure.
fn emit(args: &SqlArgs, frame: &Frame) -> Result<(), Fail> {
    if args.json {
        println!("{}", frame_json(frame));
    }
    if let Some(error) = &frame.error {
        if frame.state == QueryState::NoView {
            if !args.json {
                eprintln!("mrd sql: {error}");
            }
            return Err(Fail::tool(format!("NO_VIEW: {error}")));
        }
        return Err(Fail::tool(format!("query failed: {error}")));
    }
    if !args.json {
        print_human(frame);
    }
    Ok(())
}

/// The OD9 buffered top-level JSON document.
fn frame_json(frame: &Frame) -> String {
    let columns: Vec<Value> = frame
        .columns
        .iter()
        .map(|c| json!({ "name": c.name, "type": c.ty }))
        .collect();
    let doc = json!({
        "schema_version": JSON_SCHEMA_VERSION,
        "as_of_fingerprint": frame.as_of,
        "live_source": frame.live_source.wire(),
        "stale": frame.stale,
        "state": frame.state.wire(),
        // The SECOND witness's verdict, beside the md plane's (§6.3). It is a
        // separate key because the two planes name different remedies.
        "base_plane": frame.base.wire(),
        "columns": columns,
        "rows": frame.rows,
        "row_count": frame.rows.len(),
        "error": frame.error,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
}

/// Print the human freshness banner + a simple aligned table.
fn print_human(frame: &Frame) {
    println!("{}", banner(frame));
    println!("{}", base_banner(frame));
    if frame.columns.is_empty() {
        return;
    }
    let header = frame
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join("\t");
    println!("{header}");
    for row in &frame.rows {
        let line = row.iter().map(cell_text).collect::<Vec<_>>().join("\t");
        println!("{line}");
    }
    println!("({} row{})", frame.rows.len(), plural(frame.rows.len()));
}

/// The one-line freshness banner (§Q3 honest tense).
fn banner(frame: &Frame) -> String {
    let as_of = frame.as_of.as_deref().unwrap_or("(none)");
    match frame.state {
        QueryState::FreshAtSample => {
            format!("-- FRESH_AT_SAMPLE (as_of == live at the post-result sample; as_of={as_of})")
        }
        QueryState::FreshAtEntry => {
            let live = frame.live.as_deref().unwrap_or("(none)");
            format!(
                "-- FRESH_AT_ENTRY (as_of is the corpus as folded when the daemon accepted this call; it has moved since; as_of={as_of}, live={live})"
            )
        }
        QueryState::Stale => {
            let live = frame.live.as_deref().unwrap_or("(none)");
            format!("-- STALE (as_of != live; as_of={as_of}, live={live})")
        }
        QueryState::Raced => {
            let live = frame.live.as_deref().unwrap_or("(none)");
            format!(
                "-- RACED (--fresh could not reach as_of == live in its bound; as_of={as_of}, live={live})"
            )
        }
        QueryState::Unverified => format!(
            "-- UNVERIFIED (the query failed, so no liveness fold certified rows; as_of={as_of})"
        ),
        QueryState::NoView => "-- NO_VIEW (no buildable corpus)".to_owned(),
    }
}

/// The base plane's own line (`base-projection.md` §6.3). It is a SEPARATE
/// sentence from the md banner on purpose: the two planes have different
/// remedies, so a caller who just wrote markdown is never told their Bases
/// moved — and the unmeasured cells say so rather than staying silent.
fn base_banner(frame: &Frame) -> &'static str {
    match frame.base {
        BaseTense::Matched => "-- base plane: matched (the .base members are as built)",
        BaseTense::Moved => {
            "-- base plane: MOVED (a .base file changed; the md corpus is judged separately above)"
        }
        BaseTense::CannotSay => "-- base plane: cannot say (the base walk did not complete)",
        BaseTense::NotWalked => "-- base plane: not walked (not measured — never 'measured empty')",
    }
}

/// Render one JSON cell as human table text (`null` → empty, strings unquoted).
fn cell_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::Connection;

    /// § A.11, the CLI ladder: a daemon that accepted the workspace and then
    /// dropped the query answers `NO_VIEW` — `None` would send the caller to
    /// an in-process build of the whole corpus beside that daemon. With no
    /// daemon at the socket the answer stays `None`, so a workspace no daemon
    /// serves still answers from the local rungs.
    #[test]
    fn a_daemon_that_drops_the_query_answers_no_view_not_a_local_build() {
        use std::io::{BufRead as _, Write as _};
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let args = SqlArgs::parse(&["SELECT 1".to_owned()]).expect("parse");
        assert!(
            daemon_route_at(&socket, dir.path(), &args).is_none(),
            "no daemon: the local rungs serve"
        );

        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        let daemon = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut writer = stream;
            let mut line = String::new();
            reader.read_line(&mut line).expect("hello");
            writer
                .write_all(b"{\"ok\":true,\"body\":{\"caps\":[\"sql\"]}}\n")
                .expect("hello answer");
            line.clear();
            reader.read_line(&mut line).expect("sql");
            // Gone mid-request: the connection closes with no answer.
        });
        let frame = daemon_route_at(&socket, dir.path(), &args).expect("a frame, not the ladder");
        daemon.join().expect("fake daemon");
        assert!(frame.state == QueryState::NoView);
        let error = frame.error.expect("the cause is named");
        assert!(
            error.contains("closed the connection without answering"),
            "{error}"
        );
    }

    /// § A.11, the CLI ladder: a socket that refuses while its pidfile names a
    /// running daemon is that daemon in its stop — listener closed, drawer
    /// still held — so it answers `NO_VIEW` like an accepted call that did not
    /// complete. A refused socket whose pidfile names an exited process is a
    /// daemon gone without cleanup, and the local rungs serve.
    #[test]
    fn a_refusing_socket_of_a_running_daemon_answers_no_view_not_a_local_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let pidfile = socket.with_extension("pid");
        let args = SqlArgs::parse(&["SELECT 1".to_owned()]).expect("parse");
        // Bound, then closed: the socket file stays and nothing accepts, so a
        // connect is refused — what a stopping daemon leaves while it drains.
        drop(std::os::unix::net::UnixListener::bind(&socket).expect("bind"));

        let mut exited = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let exited_pid = exited.id();
        exited.wait().expect("reap");
        std::fs::write(&pidfile, format!("{exited_pid}\n")).expect("pidfile");
        assert!(
            daemon_route_at(&socket, dir.path(), &args).is_none(),
            "a daemon gone without cleanup: the local rungs serve"
        );

        // This test process (the `mrd` crate's test binary) stands in for the
        // running daemon.
        std::fs::write(&pidfile, format!("{}\n", std::process::id())).expect("pidfile");
        let frame = daemon_route_at(&socket, dir.path(), &args)
            .expect("a refusing running daemon answers NO_VIEW, not the ladder");
        assert!(frame.state == QueryState::NoView);
        let error = frame.error.expect("the cause is named");
        assert!(
            error.contains("refused this call") && error.contains(&std::process::id().to_string()),
            "{error}"
        );
    }

    #[test]
    fn retry_refusals_do_not_select_the_local_fallback() {
        let retry = json!({"ok": false, "error": {"code": "future_busy", "recovery": "retry"}});
        assert!(daemon_sql_frame(&retry).expect("refusal frame").state == QueryState::NoView);
        let environment = json!({"ok": false, "error": {"code": "io_error", "recovery": "env"}});
        assert!(
            daemon_sql_frame(&environment).is_none(),
            "legacy initial I/O behavior"
        );
    }

    #[test]
    fn parse_defaults() {
        let args = SqlArgs::parse(&["SELECT 1".to_owned()]).expect("parse");
        assert!(args.currency == Currency::Entry && !args.json && !args.rebuild);
        assert_eq!(args.query.as_deref(), Some("SELECT 1"));
    }

    #[test]
    fn snapshot_and_fresh_are_mutually_exclusive() {
        let args = ["--snapshot", "--fresh", "SELECT 1"].map(str::to_owned);
        assert!(SqlArgs::parse(&args).is_err());
    }

    #[test]
    fn parse_separator_admits_a_query_opening_with_a_comment() {
        let q = "-- c\nSELECT 1";
        let args = SqlArgs::parse(&["--json".to_owned(), "--".to_owned(), q.to_owned()])
            .expect("parse after --");
        assert!(args.json);
        assert_eq!(args.query.as_deref(), Some(q));
        assert!(SqlArgs::parse(&[q.to_owned()]).is_err());
        assert!(SqlArgs::parse(&["--".to_owned(), q.to_owned(), "x".to_owned()]).is_err());
    }

    #[test]
    fn parse_verify_is_refused_as_unknown() {
        // `--verify` belonged to the dropped published-view path; the ephemeral
        // build always folds, so the flag must fail loud, not silently no-op.
        assert!(SqlArgs::parse(&["--verify".to_owned(), "SELECT 1".to_owned()]).is_err());
    }

    #[test]
    fn parse_cwd_inline_and_spaced() {
        let inline = SqlArgs::parse(&["--cwd=/somewhere".to_owned(), "SELECT 1".to_owned()])
            .expect("inline");
        assert_eq!(inline.cwd.as_deref(), Some(Path::new("/somewhere")));

        let spaced = SqlArgs::parse(&[
            "--cwd".to_owned(),
            "/somewhere".to_owned(),
            "SELECT 1".to_owned(),
        ])
        .expect("spaced");
        assert_eq!(spaced.cwd.as_deref(), Some(Path::new("/somewhere")));
    }

    #[test]
    fn parse_missing_query_is_error_unless_rebuilding() {
        assert!(SqlArgs::parse(&["--json".to_owned()]).is_err());
        // `--rebuild` alone is a complete invocation (ruling OQ3).
        let args = SqlArgs::parse(&["--rebuild".to_owned()]).expect("rebuild alone");
        assert!(args.rebuild && args.query.is_none());
    }

    #[test]
    fn list_cells_render_per_row_values_not_column_debug_dumps() {
        // F1: a list cell (e.g. `section.hpath` VARCHAR[]) used to fall through
        // the JSON conversion's debug arm, which prints the ENTIRE column's
        // Arrow dump plus a row index for every cell. Each cell must carry its
        // own row's values only, as a real JSON array — the `--json` face gets
        // the array, the human face renders it as a compact JSON field.
        let conn = Connection::open_in_memory().unwrap();
        let (cols, rows) = view::store::run_query(
            &conn,
            "SELECT * FROM (VALUES (['a','b']), (['c'])) t(hpath)",
        )
        .expect("query");
        assert_eq!(cols[0].ty, "LIST");
        assert_eq!(rows[0][0], json!(["a", "b"]));
        assert_eq!(rows[1][0], json!(["c"]));
        assert_eq!(cell_text(&rows[0][0]), r#"["a","b"]"#);
    }

    #[test]
    fn excluded_note_promise_matches_the_machine_answer() {
        // F3: the stderr note used to promise the complete list on "the
        // `excluded` key of the machine answer (`--json`)" — but sql's
        // frame_json emits NO such key, and never should (4807 paths in every
        // answer is a token bomb; the anti-silence law wants count + sample +
        // a TRUE pointer, §12.1). The two halves are asserted together so a
        // change to either drags the other into the same commit: the frame
        // stays excluded-free, and the note points at the one carrier that
        // really serves the list — the bare `mrd links --json` enumeration.
        let frame = Frame {
            as_of: Some("f0".to_owned()),
            live: Some("f0".to_owned()),
            live_source: LiveSource::Fold,
            stale: Some(false),
            state: QueryState::FreshAtSample,
            base: BaseTense::Matched,
            columns: vec![],
            rows: vec![],
            error: None,
        };
        let doc: Value = serde_json::from_str(&frame_json(&frame)).expect("frame json");
        assert!(
            doc.get("excluded").is_none(),
            "sql's machine answer must not carry the excluded list"
        );

        let note = crate::excluded_note(4807, "a, b, c and 4804 more");
        assert!(
            note.contains("`mrd links --json`"),
            "the note must point at the carrier that serves the complete list: {note}"
        );
        assert!(
            !note.contains("the machine answer (`--json`"),
            "the self-referential promise is the F3 lie — sql's own --json has no `excluded` key: {note}"
        );
    }

    /// The ephemeral lane's containment is plain config (NO-SANDBOX ruling):
    /// spill is bounded, nothing is locked, nothing is disabled.
    #[test]
    fn spill_containment_bounds_spill_and_locks_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        view::store::apply_spill_containment(&conn, &std::env::temp_dir().join("mrd-sql-spill"))
            .expect("apply spill containment");

        let budget: String = conn
            .query_row(
                "SELECT value FROM duckdb_settings() WHERE name = 'max_temp_directory_size'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !budget.contains('%'),
            "the spill budget must be a bounded size, never a %-of-disk default: {budget}"
        );
        assert!(
            conn.execute_batch("SET memory_limit='2GB'").is_ok(),
            "the containment locks nothing — a caller SET succeeds"
        );
    }

    #[test]
    fn daemon_route_oom_retry_once_bounded_and_skips_other_errors() {
        use std::io::{BufRead as _, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let serve = |socket: &Path, responses: Vec<Value>| {
            let listener = std::os::unix::net::UnixListener::bind(socket).expect("bind");
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let bg = std::thread::spawn(move || {
                for resp in responses {
                    let (stream, _) = listener.accept().expect("accept");
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    let mut writer = stream;
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("hello");
                    writer
                        .write_all(b"{\"ok\":true,\"body\":{\"caps\":[\"sql\"]}}\n")
                        .expect("hello answer");
                    line.clear();
                    reader.read_line(&mut line).expect("sql");
                    calls_bg.fetch_add(1, Ordering::SeqCst);
                    writer
                        .write_all(format!("{resp}\n").as_bytes())
                        .expect("sql answer");
                }
            });
            (calls, bg)
        };
        let err_resp = |msg: &str| {
            json!({
                "ok": true,
                "body": {
                    "as_of_fingerprint": "b3c:abc", "live": null, "state": "UNVERIFIED",
                    "columns": [], "rows": [], "row_count": 0, "error": msg
                }
            })
        };
        let oom = err_resp("Out of Memory Error: failed to allocate data of size 4.0 KiB");
        let ok = json!({
            "ok": true,
            "body": {
                "as_of_fingerprint": "b3c:abc", "live": "b3c:abc", "state": "FRESH_AT_SAMPLE",
                "columns": [{"name": "n", "type": "INTEGER"}], "rows": [[1]], "row_count": 1, "error": null
            }
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let args = SqlArgs::parse(&["SELECT 1".to_owned()]).expect("parse");

        // (a) OOM retried once and then answers.
        let s1 = dir.path().join("a.sock");
        let (c1, bg1) = serve(&s1, vec![oom.clone(), ok]);
        let f1 =
            daemon_route_at_with_retry_delay(&s1, dir.path(), &args, Duration::from_millis(10))
                .expect("frame");
        bg1.join().expect("server");
        assert_eq!(c1.load(Ordering::SeqCst), 2);
        assert!(f1.error.is_none() && f1.state == QueryState::FreshAtSample);

        // (b) Twice refused stops at 2 calls.
        let s2 = dir.path().join("b.sock");
        let (c2, bg2) = serve(&s2, vec![oom.clone(), oom]);
        let f2 = daemon_route_at_with_retry_delay(&s2, dir.path(), &args, Duration::from_millis(5))
            .expect("frame");
        bg2.join().expect("server");
        assert_eq!(c2.load(Ordering::SeqCst), 2);
        assert!(f2.state == QueryState::Unverified);

        // (c) Another error (even quoting "Out of Memory") is not retried.
        let s3 = dir.path().join("c.sock");
        let (c3, bg3) = serve(
            &s3,
            vec![err_resp(
                "Catalog Error: Table with name \"Out of Memory\" does not exist!",
            )],
        );
        let f3 = daemon_route_at_with_retry_delay(&s3, dir.path(), &args, Duration::from_millis(5))
            .expect("frame");
        bg3.join().expect("server");
        assert_eq!(c3.load(Ordering::SeqCst), 1);
        assert!(f3.state == QueryState::Unverified);
    }
}
