//! Bash process supervision (U6a, decision #21, review S3) — exec one block
//! in its own process group, wall-clock timeout → group SIGKILL, stdout/stderr
//! capture.
//!
//! # Laws
//! - **Invocation cwd (U16):** child inherits the process cwd; never chdir
//!   into scratch. "DO NOT CHANGE THE RUNNING PATH."
//! - **Process group:** `process_group(0)` so timeout can SIGKILL the whole
//!   group (background children included).
//! - **No `fork()`:** the spawn carries no `pre_exec` closure, so std takes
//!   `posix_spawn` (`clone3` with `CLONE_VM|CLONE_VFORK`). A closure forces
//!   `fork()`, which copies the engine's page tables and arms copy-on-write on
//!   every page for each child — hundreds of milliseconds of kernel time per
//!   spawn at the daemon's size, charged to every writing thread
//!   (`docs/run-plane.md` § Bash).
//! - **Timeout:** wall-clock from spawn; on expiry SIGKILL the group and
//!   report [`ExecStatus::Timeout`] (distinct from signaled/nonzero).
//! - **Pipes:** stdout/stderr collected; stderr is diagnostic only.
//! - **No shell interpretation beyond bash -c:** source is the block body.
//!
//! # The bracket
//!
//! [`exec`] / [`exec_streaming`] over [`ExecSpec`] ARE the `exec_bracket()`
//! the hook-support design names (§ 1.4, § 2.2 step 4): one generic process
//! contract, called by both lanes — the shipped task path
//! (`dispatch_bash::dispatch`, through [`ExecSpec::task`]) and the fire path
//! (`modes::ProcessSeam`), the latter with no receipt and no run lock. The
//! design's name is kept in the prose rather than stamped on the symbol: the
//! task path's call sites are older than the design and renaming them buys a
//! reader nothing that this paragraph does not.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The default wall-clock timeout when the root's declaration configures none
/// (`run.timeout_secs`). The safe value: a root raises it, never lowers into it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(5);

/// One bash step to supervise. Identity-free: the invocation id, receipts,
/// and roots are the dispatcher's business.
#[derive(Debug)]
pub struct ExecSpec<'a> {
    /// What the interpreter is handed — inline source, or a staged file.
    pub program: Program<'a>,
    /// Contract-validated positional args (`$1`…).
    pub args: &'a [String],
    /// Contract-validated declared env — overlays the inherited daemon
    /// environment (run-env ruling, 2026-08-16: the child inherits the
    /// process environment; declared pairs shadow inherited values).
    pub env: &'a BTreeMap<String, String>,
    /// The caller-created out-of-tree scratch directory — the artifact
    /// location. NOT the cwd (U16): the step inherits the invocation cwd.
    pub scratch: &'a Path,
    /// The project root, exported to the step as `$MERIDIAN_PROJECT_ROOT`
    /// (P6). Convenience only — it confers no write authority, and a stray
    /// write under it refuses convergence (module docs).
    pub project_root: &'a Path,
    /// The wall-clock ceiling (#21).
    pub timeout: Duration,
    /// The step's working directory. `None` is U16 as written — the step
    /// inherits the invocation cwd (the CLI entry). The § A.8 wire arm
    /// passes the bound workspace root: a daemon has no meaningful cwd.
    pub step_cwd: Option<&'a Path>,
    /// `argv[0]` — the interpreter (hook-support design § 1.4: *a new
    /// language is `argv[0]`, not a concept*). [`BASH`] on the shipped task
    /// path, where it is the only language the plane dispatches on.
    pub interpreter: &'a str,
    /// What to write on the child's stdin, then close.
    ///
    /// `None` is `Stdio::null()` — the shipped task path, byte-unchanged. A
    /// `Some` is the amended `run` entry's pipe (§ 1.3, § 1.4): a hook's
    /// official input JSON, so a `settings.json` script's bytes run
    /// unchanged.
    pub stdin: Option<&'a str>,
}

/// The interpreter the shipped task path runs — its only one.
pub const BASH: &str = "bash";

/// How the interpreter receives the program — a closed set, because the two
/// lanes differ in exactly this and nothing else.
///
/// `-c` is a **shell** convention, not a universal one, so it cannot be the
/// contract for a plane whose law is *"a new language is `argv[0]`, not a
/// concept"* (design § 1.4). Measured 2026-08-23, card `hook-02-mrd-run-exec`:
/// `node -c 'console.log("ran")'` → `Cannot find module '/…/console.log("ran")'`
/// exit 1 (node reads `-c` as `--check`, i.e. a FILE path); `bun -c` →
/// `error: File not found`; `deno`'s `-c` is its config-file flag. The design's
/// own `exec("bun", block = "check")` example cannot run under `-c`, and a
/// `node` entry would answer exit 1 with a `MODULE_NOT_FOUND` stderr that
/// reads like the script's own verdict.
///
/// Handing the interpreter a **file** is the one convention every interpreter
/// honours, and it is the design's own word for it: *"staged bytes cached by
/// block rev"*.
#[derive(Debug)]
pub enum Program<'a> {
    /// `<interpreter> -c <source> mrd-task <args…>` — the SHIPPED task path,
    /// byte-unchanged, `$0` = `mrd-task`. Only a shell honours it.
    Inline(&'a str),
    /// `<interpreter> <file> <args…>` — an exec'd entry's staged bytes. `$0`
    /// is the staged file; stdin, env, cwd and the exit contract are the
    /// bracket's, unchanged, so *the script's bytes run unchanged* holds.
    Staged(&'a Path),
}

impl<'a> ExecSpec<'a> {
    /// The shipped task-path spec: `bash -c`, no stdin. Named so the two new
    /// fields do not have to be spelled at every existing call site with
    /// values that mean "as before".
    #[must_use]
    pub fn task(
        source: &'a str,
        args: &'a [String],
        env: &'a BTreeMap<String, String>,
        scratch: &'a Path,
        project_root: &'a Path,
        timeout: Duration,
        step_cwd: Option<&'a Path>,
    ) -> Self {
        Self {
            program: Program::Inline(source),
            args,
            env,
            scratch,
            project_root,
            timeout,
            step_cwd,
            interpreter: BASH,
            stdin: None,
        }
    }
}

/// How the step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecStatus {
    /// The block exited on its own.
    Exited {
        /// Its exit code.
        code: i32,
    },
    /// The block was killed by a signal the supervisor did not send.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// The wall-clock ceiling passed — the supervisor `SIGKILL`ed the group.
    /// A DISTINCT report state (#21), never folded into `Exited`.
    TimedOut {
        /// The ceiling that was enforced.
        limit: Duration,
    },
}

impl ExecStatus {
    /// True exactly for a clean `exit 0`.
    #[must_use]
    pub fn success(&self) -> bool {
        matches!(self, ExecStatus::Exited { code: 0 })
    }
}

/// What one supervised step produced: how it ended and everything it wrote.
#[derive(Debug)]
pub struct ExecResult {
    /// How the step ended.
    pub status: ExecStatus,
    /// Captured stdout ([`exec`] path; empty on the [`exec_streaming`] path,
    /// where the consumer owns the bytes).
    pub stdout: Vec<u8>,
    /// Captured stderr (diagnostics for the report).
    pub stderr: Vec<u8>,
}

/// Run one bash step, capturing stdout in memory — the plain seam.
///
/// # Errors
/// I/O failure spawning or wiring the child — nothing ran.
pub fn exec(spec: &ExecSpec<'_>) -> io::Result<ExecResult> {
    let (mut result, stdout) = exec_streaming(spec, |mut out| {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    })?;
    result.stdout = stdout;
    Ok(result)
}

/// Run one bash step with a caller-supplied stdout consumer — the U8 seam.
/// `stdout` runs on a supervisor thread WHILE the child runs (the live tee);
/// the step-end group SIGKILL closes the pipe, so a consumer that reads to
/// EOF always terminates. [`ExecResult::stdout`] is empty on this path — the
/// consumer's return value carries whatever it built (e.g. a sealed
/// `StdoutRecord`).
///
/// # Errors
/// I/O failure spawning or wiring the child — nothing ran and the consumer
/// was never called.
///
/// # Panics
/// If the `stdout` consumer panics, the panic propagates from its join.
pub fn exec_streaming<T, F>(spec: &ExecSpec<'_>, stdout: F) -> io::Result<(ExecResult, T)>
where
    F: FnOnce(ChildStdout) -> T + Send,
    T: Send,
{
    let mut cmd = Command::new(spec.interpreter);
    match spec.program {
        // The shipped task path: `$0` is `mrd-task` and `$1…` are the
        // contract-validated args.
        Program::Inline(source) => {
            cmd.arg("-c").arg(source).arg("mrd-task").args(spec.args);
        }
        // An exec'd entry: the program IS a file, so `argv[0]` is free.
        Program::Staged(file) => {
            cmd.arg(file).args(spec.args);
        }
    }
    cmd
        // Run-env law: the child INHERITS the daemon's
        // environment — no `env_clear`. A task whose `^env` gate needs a
        // daemon-held variable must see it without redeclaring it.
        .envs(spec.env)
        // After `envs`, so a declared key cannot shadow the plane's own.
        .env("MERIDIAN_PROJECT_ROOT", spec.project_root)
        // Absent stdin stays `null()`: the shipped task path is byte-unchanged.
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // U16 as written when `None` (the step runs where the process runs); the
    // § A.8 wire arm names the bound workspace root — a daemon's own cwd is
    // not a fact any caller chose.
    if let Some(cwd) = spec.step_cwd {
        cmd.current_dir(cwd);
    }

    // A new process group led by the child (`kill_group` reaches it), set by
    // `posix_spawn` itself: no `pre_exec` here, which would put std on `fork()`.
    cmd.process_group(0);

    // What the child changes is its own: the step is finished from here on.
    fs::caller::landed();
    let mut child = cmd.spawn()?;

    let pid = i32::try_from(child.id()).map_err(|_| io::Error::other("pid out of range"))?;
    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let stdin_pipe = child.stdin.take();

    let (status, stderr, consumed) = thread::scope(|s| {
        // The payload is written on its own thread and the pipe closed there.
        // Writing it inline would deadlock the moment it exceeds the pipe
        // buffer (64 KiB on Linux): the parent would block on write while the
        // child blocked on a stdout nobody was draining yet. A hook's input
        // JSON routinely carries a whole tool payload, so this is the
        // ordinary case, not the pathological one.
        let payload = spec.stdin;
        let stdin_h = s.spawn(move || {
            if let (Some(mut pipe), Some(bytes)) = (stdin_pipe, payload) {
                let _ = pipe.write_all(bytes.as_bytes());
                // Dropping closes it, which is what lets `cat` see EOF.
            }
        });
        let stdout_h = s.spawn(move || stdout(stdout_pipe));
        let stderr_h = s.spawn(move || read_all(stderr_pipe));

        // Wall-clock supervision loop (#21): poll, and past the deadline
        // SIGKILL the whole group, then reap the leader.
        let deadline = Instant::now() + spec.timeout;
        let status = loop {
            match child.try_wait() {
                Err(e) => break Err(e),
                Ok(Some(st)) => break Ok(status_of(st)),
                Ok(None) => {}
            }
            if Instant::now() >= deadline {
                kill_group(pid);
                break match child.wait() {
                    Ok(_) => Ok(ExecStatus::TimedOut {
                        limit: spec.timeout,
                    }),
                    Err(e) => Err(e),
                };
            }
            thread::sleep(Duration::from_millis(10));
        };

        // Step-end reaping (S3): the group dies WITH the step, whatever the
        // exit path — a background child never writes into the post-step
        // window, and its death closes the pipes so the joins below cannot
        // hang. (Accepted micro-race: between the leader's reap and this kill
        // an emptied pgid could in principle be recycled; the window is
        // microseconds.)
        kill_group(pid);

        let consumed = stdout_h.join().expect("stdout consumer");
        let stderr = stderr_h.join().expect("stderr reader");
        stdin_h.join().expect("stdin writer");
        status.map(|st| (st, stderr, consumed))
    })?;

    Ok((
        ExecResult {
            status,
            stdout: Vec::new(),
            stderr,
        },
        consumed,
    ))
}

/// The frontmatter key carrying the wall-clock ceiling in the root's
/// declaration.
pub const TIMEOUT_KEY: &str = "run.timeout_secs";

/// Resolve the effective wall-clock timeout for a root: `run.timeout_secs` in
/// the root's own `MERIDIAN.md` declaration, else [`DEFAULT_TIMEOUT`].
/// A resource ceiling, not a capability — it gates no effect.
///
/// `root` is `None` on the ladder's `CwdDefault`: no declaring root, so the
/// compiled default stands. An absent declaration or a declaration without the
/// key is likewise the default; a present-but-malformed value refuses loud (the
/// same posture as the convention table).
///
/// # Errors
/// [`TimeoutConfigError`] — unreadable declaration or malformed value.
pub fn configured_timeout(root: Option<&Path>) -> Result<Duration, TimeoutConfigError> {
    let Some(root) = root else {
        return Ok(DEFAULT_TIMEOUT);
    };
    let declaration = match config::mount::read_root_declaration(root) {
        Ok(d) => d,
        Err(config::mount::DeclarationFault::Absent) => return Ok(DEFAULT_TIMEOUT),
        Err(config::mount::DeclarationFault::Unreadable(reason)) => {
            return Err(TimeoutConfigError {
                path: root.join(config::mount::DECLARATION_FILENAME),
                reason,
            });
        }
    };
    let Some(map) = crate::address::frontmatter(&declaration.document) else {
        return Ok(DEFAULT_TIMEOUT);
    };
    let Some((_, raw)) = map.0.iter().find(|(k, _)| k == TIMEOUT_KEY) else {
        return Ok(DEFAULT_TIMEOUT);
    };
    match raw.trim().trim_matches(['"', '\'']).parse::<u64>() {
        Ok(secs) if secs > 0 => Ok(Duration::from_secs(secs)),
        _ => Err(TimeoutConfigError {
            path: root.join(config::mount::DECLARATION_FILENAME),
            reason: format!("`{TIMEOUT_KEY}` must be a positive integer, got `{raw}`"),
        }),
    }
}

/// The root declaration's `run.timeout_secs` is unreadable or malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutConfigError {
    /// The declaration the fault was read from.
    pub path: PathBuf,
    /// What was wrong.
    pub reason: String,
}

impl std::fmt::Display for TimeoutConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused: {}: {}", self.path.display(), self.reason)
    }
}

impl std::error::Error for TimeoutConfigError {}

/// SIGKILL every member of `pid`'s process group; an already-empty group
/// (ESRCH) is fine.
fn kill_group(pid: i32) {
    // SAFETY: plain kill(2) on a negative pgid; no memory is touched.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// Map a reaped [`std::process::ExitStatus`].
fn status_of(st: std::process::ExitStatus) -> ExecStatus {
    match (st.code(), st.signal()) {
        (Some(code), _) => ExecStatus::Exited { code },
        (None, Some(signal)) => ExecStatus::Signaled { signal },
        // Unreachable on unix (a reaped status has one or the other); refuse
        // to invent an exit code.
        (None, None) => ExecStatus::Signaled { signal: 0 },
    }
}

/// Drain a pipe to a Vec until EOF (unbounded — stderr volume is time-bounded
/// by the #21 ceiling).
fn read_all<R: Read>(mut r: R) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = r.read_to_end(&mut out);
    out
}
