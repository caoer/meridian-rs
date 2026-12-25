//! The lock plane's rows for `mrd status` and `mrd check`
//! (`docs/wire-contract.md` § A.13): asked of the resident daemon's `pins`
//! door, or coloured in this process for a workspace no daemon serves. Both
//! lanes hand the verbs one row, [`wire::PinRow`], so everything downstream of
//! the rows is one code path.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use registry::Client;
use serde_json::{Value, json};
use wire::PinRow;

use crate::engine::{
    call, call_through_retries, call_through_retries_bounded, hello_has_cap, hello_identity_skew,
    refusal_text, resident_lost,
};
use crate::{Fail, Format};

/// The daemon's § A.13 answer.
pub(crate) struct LockPlane {
    /// Every declared pin, coloured: holder path order, then lock order.
    pub(crate) rows: Vec<PinRow>,
    /// The declined class of the markdown the hash domain left out.
    pub(crate) excluded: Vec<String>,
}

/// One greeted, workspace-bound daemon connection shared across `pins` and
/// `sql` ops within a single `mrd check` invocation.
pub(crate) struct DaemonSession {
    pub(crate) writer: UnixStream,
    pub(crate) reader: BufReader<UnixStream>,
    pub(crate) socket: PathBuf,
    next_id: u64,
}

/// Result of probing the running resident daemon for an already-registered
/// workspace without registering a new one (used by `mrd check` so a one-shot
/// check in a throwaway git worktree never adds a corpus, watcher, or SQL
/// store to the shared daemon).
pub(crate) enum HeldDaemon {
    /// Connected and greeted on a workspace the daemon already holds.
    Held(DaemonSession),
    /// A daemon is running, but does not hold this workspace; the workspaces
    /// it does hold.
    NotHeld(Vec<PathBuf>),
    /// No daemon is listening (or the daemon refused `hello` / lacks a
    /// required cap); caller degrades in-process and voices the degrade note.
    Unavailable,
}

/// Outcome of connecting on another held checkout of `workspace`'s repository
/// for § A.11.1 `sql_worktree`.
pub(crate) enum CheckoutConnect {
    /// No held checkout of this repository exists (or `workspace` is not in a
    /// git repository).
    NoCheckout,
    /// Connected and greeted on the held checkout with every required cap.
    Connected(DaemonSession, PathBuf),
    /// A held checkout of this repository exists, but the daemon could not be
    /// greeted (socket error, refused `hello`, build-identity skew, or a
    /// missing required cap); the reason is voiced once before falling back.
    Fallback(PathBuf, String),
}

impl DaemonSession {
    /// Dial the resident daemon (auto-spawning if down), send `hello` for
    /// `workspace`, verify the 0025 build identity, and confirm every required
    /// cap is advertised.
    ///
    /// `Ok(None)` = no daemon serves this workspace, or the daemon lacks a
    /// required cap (e.g. an older daemon without `sql`), so the caller degrades
    /// to the in-process lane.
    pub(crate) fn connect(workspace: &Path, required_caps: &[&str]) -> Result<Option<Self>, Fail> {
        let dialing = timing::phase("daemon.dial");
        let Ok(client) = Client::from_default() else {
            return Ok(None);
        };
        let Some(stream) = crate::engine::connect_or_spawn(&client)? else {
            return Ok(None);
        };
        let socket = client.socket_path().to_path_buf();
        let session = Self::greet_stream(stream, socket, workspace, required_caps)?;
        dialing.stop();
        Ok(session)
    }

    /// Connect to an already-running resident daemon ONLY when `list` reports
    /// that the daemon already holds `workspace`. Never auto-spawns a daemon
    /// and never calls `hello { workspace }` for an unregistered workspace.
    pub(crate) fn connect_if_held(
        workspace: &Path,
        required_caps: &[&str],
    ) -> Result<HeldDaemon, Fail> {
        let dialing = timing::phase("daemon.dial");
        let Ok(client) = Client::from_default() else {
            return Ok(HeldDaemon::Unavailable);
        };
        let socket = client.socket_path().to_path_buf();
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::ConnectionRefused
                    && let Some(pid) = crate::sql::running_daemon_pid(&socket.with_extension("pid"))
                {
                    return Err(Fail::tool(format!(
                        "the resident daemon (pid {pid}) refused this call: its socket is closed \
                         while the process still runs, most often finishing a stop that still \
                         holds the corpus; the corpus is not built in-process beside it — retry"
                    )));
                }
                return Ok(HeldDaemon::Unavailable);
            }
        };
        registry::wedge::bind(&stream).map_err(|e| resident_lost(&e))?;
        let mut writer = stream.try_clone().map_err(|e| resident_lost(&e))?;
        let mut reader = BufReader::new(stream);

        let listed = call(&mut writer, &mut reader, &socket, &json!({ "op": "list" }))
            .map_err(|e| resident_lost(&e))?;
        let held: Vec<PathBuf> = listed
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("workspace")?.as_str().map(PathBuf::from))
            .collect();
        if !held.iter().any(|path| path == workspace) {
            dialing.stop();
            return Ok(HeldDaemon::NotHeld(held));
        }

        let session = Self::greet_parts(writer, reader, socket, workspace, required_caps)?;
        dialing.stop();
        Ok(match session {
            Some(session) => HeldDaemon::Held(session),
            None => HeldDaemon::Unavailable,
        })
    }

    /// Connect on the workspace of `held` that is another checkout of
    /// `workspace`'s git repository, the main worktree first. Returns
    /// [`CheckoutConnect::NoCheckout`] when no held checkout of this repository
    /// exists, [`CheckoutConnect::Connected`] when greeted with every required
    /// cap, and [`CheckoutConnect::Fallback`] with the checkout and reason when
    /// connecting or greeting failed (including build-identity skew, refused
    /// `hello`, or a missing cap) so the caller voices why it fell back.
    pub(crate) fn connect_to_checkout_of(
        workspace: &Path,
        held: &[PathBuf],
        required_caps: &[&str],
    ) -> CheckoutConnect {
        let repo = git::Repo::at(workspace);
        let Ok(top) = repo.top_level() else {
            return CheckoutConnect::NoCheckout;
        };
        let Ok(worktrees) = repo.worktrees() else {
            return CheckoutConnect::NoCheckout;
        };
        let canonical = |path: &Path| workspace::canonicalize(path).ok();
        // The workspace may sit below the top level of its checkout; its
        // counterpart sits at the same place in the other one.
        let Some(top) = canonical(&top) else {
            return CheckoutConnect::NoCheckout;
        };
        let Ok(below) = workspace.strip_prefix(top) else {
            return CheckoutConnect::NoCheckout;
        };
        let Some(checkout) = worktrees
            .iter()
            .filter_map(|worktree| canonical(&worktree.join(below)))
            .find(|path| path != workspace && held.contains(path))
        else {
            return CheckoutConnect::NoCheckout;
        };
        let client = match Client::from_default() {
            Ok(client) => client,
            Err(error) => {
                return CheckoutConnect::Fallback(
                    checkout,
                    format!("cannot resolve daemon socket: {error}"),
                );
            }
        };
        let socket = client.socket_path().to_path_buf();
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(error) => {
                return CheckoutConnect::Fallback(
                    checkout,
                    format!("cannot connect to daemon socket: {error}"),
                );
            }
        };
        if let Err(error) = registry::wedge::bind(&stream) {
            return CheckoutConnect::Fallback(
                checkout,
                format!("cannot bind daemon socket timeouts: {error}"),
            );
        }
        let writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(error) => {
                return CheckoutConnect::Fallback(
                    checkout,
                    format!("cannot clone daemon socket: {error}"),
                );
            }
        };
        let reader = BufReader::new(stream);
        match Self::greet_checkout_parts(writer, reader, socket, &checkout, required_caps) {
            Ok(session) => CheckoutConnect::Connected(session, checkout),
            Err(reason) => CheckoutConnect::Fallback(checkout, reason),
        }
    }

    fn greet_checkout_parts(
        mut writer: UnixStream,
        mut reader: BufReader<UnixStream>,
        socket: PathBuf,
        workspace: &Path,
        required_caps: &[&str],
    ) -> Result<Self, String> {
        let hello = json!({
            "op": "hello",
            "proto": 1,
            "contract": "v3",
            "workspace": workspace.to_string_lossy(),
        });
        let greeted = call(&mut writer, &mut reader, &socket, &hello)
            .map_err(|e| format!("daemon greeting lost ({e})"))?;
        if greeted.get("ok").and_then(Value::as_bool) != Some(true) {
            let refusal = greeted
                .get("error")
                .and_then(|e| serde_json::from_value::<wire::ErrorBody>(e.clone()).ok());
            return Err(refusal.map_or_else(
                || format!("daemon refused hello: {greeted}"),
                |error| format!("daemon refused hello: {}", refusal_text(&error)),
            ));
        }
        hello_identity_skew(greeted.get("body"), &socket)?;
        for cap in required_caps {
            if !hello_has_cap(greeted.get("body"), cap) {
                return Err(format!("daemon does not advertise `{cap}`"));
            }
        }
        Ok(Self {
            writer,
            reader,
            socket,
            next_id: 1,
        })
    }

    /// Open a secondary connection to an already-verified daemon socket for
    /// parallel read-only `sql` queries. Returns `None` on any connect or
    /// handshake miss so the primary connection can carry the work instead.
    pub(crate) fn connect_additional(
        socket: &Path,
        workspace: &Path,
        required_caps: &[&str],
    ) -> Option<Self> {
        let stream = UnixStream::connect(socket).ok()?;
        registry::wedge::bind(&stream).ok()?;
        Self::greet_stream(stream, socket.to_path_buf(), workspace, required_caps)
            .ok()
            .flatten()
    }

    fn greet_stream(
        stream: UnixStream,
        socket: PathBuf,
        workspace: &Path,
        required_caps: &[&str],
    ) -> Result<Option<Self>, Fail> {
        let writer = stream.try_clone().map_err(|e| resident_lost(&e))?;
        let reader = BufReader::new(stream);
        Self::greet_parts(writer, reader, socket, workspace, required_caps)
    }

    fn greet_parts(
        mut writer: UnixStream,
        mut reader: BufReader<UnixStream>,
        socket: PathBuf,
        workspace: &Path,
        required_caps: &[&str],
    ) -> Result<Option<Self>, Fail> {
        let hello = json!({
            "op": "hello",
            "proto": 1,
            "contract": "v3",
            "workspace": workspace.to_string_lossy(),
        });
        let greeted =
            call(&mut writer, &mut reader, &socket, &hello).map_err(|e| resident_lost(&e))?;
        if greeted.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        hello_identity_skew(greeted.get("body"), &socket).map_err(Fail::tool)?;
        for cap in required_caps {
            if !hello_has_cap(greeted.get("body"), cap) {
                return Ok(None);
            }
        }
        Ok(Some(Self {
            writer,
            reader,
            socket,
            next_id: 1,
        }))
    }

    /// Send one request through the daemon's `retry` loop, stamping a
    /// connection-unique `id`.
    pub(crate) fn call(&mut self, workspace: &Path, mut request: Value) -> Result<Value, Fail> {
        self.stamp(&mut request);
        call_through_retries(
            &mut self.writer,
            &mut self.reader,
            &self.socket,
            workspace,
            &request,
        )
        .map_err(|e| resident_lost(&e))
    }

    /// Send one `sql_worktree` request through the daemon's bounded `retry`
    /// loop: `corpus_warming` polls cheaply up to `WEDGE_CAP`, while other
    /// `retry`-class refusals (`lock_timeout`, `workspace_busy`, `corpus_race`)
    /// retry at most `max_busy_tries` attempts before returning the last
    /// refusal.
    pub(crate) fn call_worktree(
        &mut self,
        checkout: &Path,
        mut request: Value,
        max_busy_tries: usize,
    ) -> std::io::Result<Value> {
        self.stamp(&mut request);
        call_through_retries_bounded(
            &mut self.writer,
            &mut self.reader,
            &self.socket,
            checkout,
            &request,
            Some(max_busy_tries),
        )
    }

    fn stamp(&mut self, request: &mut Value) {
        let id = self.next_id;
        self.next_id += 1;
        if let Some(obj) = request.as_object_mut() {
            obj.insert("id".to_owned(), json!(id));
        }
    }

    /// Read the workspace's § A.13 `pins` rows on this connection.
    pub(crate) fn pins(&mut self, workspace: &Path, format: Format) -> Result<LockPlane, Fail> {
        let response = self.call(workspace, json!({ "op": "pins" }))?;
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            let Some(error) = response
                .get("error")
                .and_then(|e| serde_json::from_value::<wire::ErrorBody>(e.clone()).ok())
            else {
                return Err(Fail::tool(format!(
                    "the resident daemon refused `pins` with a frame that is not the §8 envelope: \
                     {response}"
                )));
            };
            crate::engine::json_error_frame(format, workspace, &error);
            return Err(Fail::tool(refusal_text(&error)));
        }
        let field = |key: &str| response.get("body").and_then(|body| body.get(key)).cloned();
        let rows = field("pins").and_then(|pins| serde_json::from_value::<Vec<PinRow>>(pins).ok());
        let Some(rows) = rows else {
            return Err(Fail::tool(format!(
                "the resident daemon answered `pins` with a body this build cannot read as the \
                 § A.13 rows: {response}"
            )));
        };
        let excluded = field("excluded")
            .and_then(|list| serde_json::from_value(list).ok())
            .unwrap_or_default();
        Ok(LockPlane { rows, excluded })
    }
}

/// How long one [`held_pages`] question may take. The caller's own walk answers
/// it too, so a daemon that is warming or stuck is not waited out.
const HELD_PAGES_WAIT: Duration = Duration::from_secs(5);

/// The `path` column of `query`, asked of the § A.11 `sql` door of a running
/// daemon that already holds `root`. `None` for every other outcome — no
/// daemon, not held, another build, a refusal, an answer that is not
/// entry-current, no answer in [`HELD_PAGES_WAIT`] — and the caller reads the
/// disk instead.
pub(crate) fn held_pages(root: &Path, query: String) -> Option<Vec<String>> {
    let asking = timing::phase("check.resolve.daemon_sql");
    let root = root.to_path_buf();
    let (answer, answered) = std::sync::mpsc::channel();
    // Dial, greeting and query share the one deadline; past it the thread is
    // left to end with this process.
    std::thread::spawn(move || {
        let _ = answer.send(ask_held_pages(&root, &query));
    });
    let pages = answered.recv_timeout(HELD_PAGES_WAIT).ok().flatten();
    asking.stop();
    pages
}

fn ask_held_pages(root: &Path, query: &str) -> Option<Vec<String>> {
    let Ok(HeldDaemon::Held(mut session)) = DaemonSession::connect_if_held(root, &["sql"]) else {
        return None;
    };
    // One round trip: a `retry` refusal means the corpus is still being built.
    let response = call(
        &mut session.writer,
        &mut session.reader,
        &session.socket,
        &json!({ "op": "sql", "id": session.next_id, "query": query }),
    )
    .ok()?;
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let body = response.get("body")?;
    if !matches!(
        body.get("state").and_then(Value::as_str),
        Some("FRESH_AT_SAMPLE" | "STALE")
    ) {
        return None;
    }
    body.get("rows")?
        .as_array()?
        .iter()
        .map(|row| Some(row.get(0)?.as_str()?.to_owned()))
        .collect()
}

/// The daemon lane: `hello` binds and warms `workspace`, then one `pins`.
///
/// `Ok(None)` = no daemon serves this workspace and the in-process lane
/// answers. Once a daemon has accepted the connection it is the answer (§ A.10,
/// the CLI ladder): every other outcome is the rows or an `Err`.
pub(crate) fn from_daemon(workspace: &Path, format: Format) -> Result<Option<LockPlane>, Fail> {
    let Some(mut session) = DaemonSession::connect(workspace, &[])? else {
        return Ok(None);
    };
    session.pins(workspace, format).map(Some)
}

/// The in-process lane's rows: the daemon's own projection of the same
/// colours.
pub(crate) fn rows(colors: Vec<view::walk::PinColor>) -> Vec<PinRow> {
    colors.into_iter().map(registry::pin_row).collect()
}

/// A row's colour as the human label, in `view`'s one spelling.
pub(crate) fn label(row: &PinRow) -> String {
    view::walk::label_parts(&row.color, row.reason.as_deref(), row.detail.as_deref())
}

/// The ref a row declares, as the lock reader spells it; empty on a
/// lock-refused row.
pub(crate) fn declared_ref(row: &PinRow) -> String {
    match (&row.object, &row.selector) {
        (None, _) => String::new(),
        (Some(object), None) => format!("{object}.md"),
        (Some(object), Some(selector)) => format!("{object}.md#{selector}"),
    }
}

/// Whether the hash domain carries the row's holder. Rows of holders it
/// excludes are part of the pin population (`docs/status.md`, the
/// pin-population clause) and of no anchoring question.
pub(crate) fn holder_in_domain(domain: &fs::domain::Domain, row: &PinRow) -> bool {
    domain.contains(Path::new(&row.holder))
}
