//! Darwin `SO_RCVTIMEO` / `SO_SNDTIMEO` `EINVAL` on a peer-closed `AF_UNIX`
//! stream (`server.rs`).
//!
//! On macOS/XNU, once a client closes an accepted Unix domain stream socket,
//! `setsockopt(SO_RCVTIMEO / SO_SNDTIMEO)` returns `EINVAL` (`InvalidInput`),
//! even while already-written pipelined requests remain buffered in the kernel
//! receive queue and readable to EOF without blocking.

use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use super::{
    ConnCtx, DetectWorkers, PushDeadlines, Session, park_for_handover_with, push_loop_with,
    serve_conn_with,
};
use crate::registry::Registry;
use crate::state::StateStore;
use crate::succession::Succession;

fn test_ctx(tmp: &TempDir) -> Arc<ConnCtx> {
    let reg_dir = tmp.path().join("registry");
    std::fs::create_dir_all(&reg_dir).unwrap();
    let listener = UnixListener::bind(reg_dir.join("daemon.sock")).unwrap();
    let lock = cache::DrawerLock::try_acquire(&reg_dir).unwrap().unwrap();
    let registry = Arc::new(Registry::new(
        StateStore::new(reg_dir.join("state.json")),
        reg_dir,
        Vec::new(),
    ));
    Arc::new(ConnCtx {
        registry,
        shutdown: Arc::new(AtomicBool::new(false)),
        deadlines: PushDeadlines {
            write: Duration::from_secs(5),
            idle_write: Duration::from_secs(60),
        },
        build_sha: None,
        succession: Arc::new(Succession::new(listener, lock)),
        detect_workers: Arc::new(DetectWorkers::default()),
    })
}

fn einval_err() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

fn counting_einval_setter(
    hits: &Arc<AtomicUsize>,
) -> impl Fn(&UnixStream, Option<Duration>) -> io::Result<()> + Clone + Send + 'static {
    let hits = Arc::clone(hits);
    move |_s: &UnixStream, _t: Option<Duration>| -> io::Result<()> {
        hits.fetch_add(1, Ordering::SeqCst);
        Err(einval_err())
    }
}

fn read_all_lines(stream: UnixStream) -> Vec<String> {
    let mut reader = BufReader::new(stream);
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 {
            break;
        }
        lines.push(line);
    }
    lines
}

fn assert_pong_line(line: &str) {
    let val: Value = serde_json::from_str(line.trim()).expect("valid JSON pong response");
    assert_eq!(
        val.get("status").and_then(Value::as_str),
        Some("pong"),
        "expected pong response, got: {val}"
    );
}

#[test]
fn darwin_peer_closed_timeout_einval_preserves_queued_pipelined_requests() {
    let tmp = TempDir::new().unwrap();
    let ctx = test_ctx(&tmp);

    // (a) Two pipelined `ping` requests + peer write-side close + injected EINVAL:
    // `serve_conn_with` must ignore the peer-closed EINVAL and drain/answer both.
    {
        let (mut client, server) = UnixStream::pair().unwrap();
        // Set before server closes its end: Darwin XNU rejects `SO_RCVTIMEO`
        // with `EINVAL` once the peer endpoint has closed.
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .write_all(b"{\"op\":\"ping\"}\n{\"op\":\"ping\"}\n")
            .unwrap();
        client.flush().unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let reading = ctx.succession.enter_held();
        let res = serve_conn_with(
            &ctx,
            server,
            Session::default(),
            reading,
            counting_einval_setter(&hits),
        );
        assert!(
            res.is_ok(),
            "(a) serve_conn_with must ignore peer-closed EINVAL and answer queued requests; got {res:?}"
        );
        assert!(
            hits.load(Ordering::SeqCst) >= 1,
            "(a) injected EINVAL setter must be exercised"
        );
        let replies = read_all_lines(client);
        assert_eq!(
            replies.len(),
            2,
            "(a) both pipelined requests must be answered, got: {replies:?}"
        );
        assert_pong_line(&replies[0]);
        assert_pong_line(&replies[1]);
    }

    // (b) Queued pipelined request across `park_for_handover_with` (abandoned handover
    // where `quiescing() == false`, so `park` hands the socket back and respawns
    // `serve_conn_with`): MUST NOT drop the socket on EINVAL+POLLHUP.
    {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(b"{\"op\":\"ping\"}\n").unwrap();
        client.flush().unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let reading = ctx.succession.enter_held();
        let res = park_for_handover_with(
            &ctx,
            server,
            Session::default(),
            reading,
            counting_einval_setter(&hits),
        );
        assert!(
            res.is_ok(),
            "(b) park_for_handover_with must ignore peer-closed EINVAL and still park/respawn; got {res:?}"
        );
        let replies = read_all_lines(client);
        assert_eq!(
            ctx.succession.wait_reading_drained(Duration::from_secs(5)),
            0,
            "(b) respawned serve_conn_with must drain cleanly"
        );
        assert_eq!(
            replies.len(),
            1,
            "(b) queued request across park_for_handover_with must be answered, got: {replies:?}"
        );
        assert_pong_line(&replies[0]);
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "(b) EINVAL must be exercised in both park_for_handover_with and respawned serve_conn_with"
        );
    }
}

#[test]
fn darwin_peer_closed_timeout_einval_empty_probe_and_open_socket() {
    let tmp = TempDir::new().unwrap();
    let ctx = test_ctx(&tmp);

    // (c) Empty connect+close probe (like `ccc-statusd` reclaimStray/peerPID):
    // returns `Ok(())` with zero connection error.
    {
        let (client, server) = UnixStream::pair().unwrap();
        drop(client);

        let hits = Arc::new(AtomicUsize::new(0));
        let reading = ctx.succession.enter_held();
        let res = serve_conn_with(
            &ctx,
            server,
            Session::default(),
            reading,
            counting_einval_setter(&hits),
        );
        assert!(
            res.is_ok(),
            "(c) empty connect+close probe must return Ok(()); got {res:?}"
        );
        assert!(
            hits.load(Ordering::SeqCst) >= 1,
            "(c) injected EINVAL setter must be exercised"
        );
    }

    // (d) Open live socket: `InvalidInput` MUST still propagate as `Err`.
    {
        let (_client, server) = UnixStream::pair().unwrap();
        let setter =
            |_s: &UnixStream, _t: Option<Duration>| -> io::Result<()> { Err(einval_err()) };
        let reading = ctx.succession.enter_held();
        let err = serve_conn_with(&ctx, server, Session::default(), reading, setter)
            .expect_err("(d) open live socket must propagate InvalidInput");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn darwin_peer_closed_timeout_einval_handover_line() {
    let tmp = TempDir::new().unwrap();
    let ctx = test_ctx(&tmp);

    // (e-closed) Handover line sibling `set_read_timeout(None)` on closed peer
    // returns `Ok(())` cleanly.
    {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .write_all(b"{\"op\":\"handover\",\"warm\":[]}\n")
            .unwrap();
        client.flush().unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let setter = move |s: &UnixStream, t: Option<Duration>| -> io::Result<()> {
            if t.is_none() {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                return Err(einval_err());
            }
            s.set_read_timeout(t)
        };
        let reading = ctx.succession.enter_held();
        let res = serve_conn_with(&ctx, server, Session::default(), reading, setter);
        assert!(
            res.is_ok(),
            "(e) handover line with peer-closed EINVAL must return Ok(()); got {res:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    // (e-open) Open live socket still propagates `InvalidInput`.
    {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .write_all(b"{\"op\":\"handover\",\"warm\":[]}\n")
            .unwrap();
        client.flush().unwrap();

        let setter = |s: &UnixStream, t: Option<Duration>| -> io::Result<()> {
            if t.is_none() {
                return Err(einval_err());
            }
            s.set_read_timeout(t)
        };
        let reading = ctx.succession.enter_held();
        let err = serve_conn_with(&ctx, server, Session::default(), reading, setter)
            .expect_err("(e-open) handover line on open socket must propagate InvalidInput");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        drop(client);
    }
}

#[test]
fn darwin_peer_closed_timeout_einval_in_push_loop() {
    let tmp = TempDir::new().unwrap();
    let ctx = test_ctx(&tmp);
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    ctx.registry.warm_or_build(&canonical).unwrap();

    // (1) `set_write_timeout` EINVAL on closed peer returns `Ok(())`.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        drop(client);
        let hits = Arc::new(AtomicUsize::new(0));
        let guard = ctx.registry.subscribe(&canonical);
        let pushing = ctx.succession.enter_push(Arc::clone(guard.ring()), 0);
        let res = push_loop_with(
            &canonical,
            &ctx.registry,
            &mut server,
            wire_serve::rev::Rev::V3,
            0,
            guard,
            &ctx.shutdown,
            &ctx.succession,
            &ctx.detect_workers,
            pushing,
            ctx.deadlines,
            counting_einval_setter(&hits),
            |_s, _t| Ok(()),
        );
        assert!(
            res.is_ok(),
            "push_loop_with must return Ok(()) on peer-closed write timeout EINVAL; got {res:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "write timeout EINVAL mock must be exercised"
        );
    }

    // (2) `probe.set_read_timeout` EINVAL on closed peer returns `Ok(())`.
    // Use a no-op `set_write_timeout` so Darwin does not short-circuit before
    // `probe.set_read_timeout` runs after `drop(client)`.
    {
        let (client, mut server) = UnixStream::pair().unwrap();
        drop(client);
        let hits = Arc::new(AtomicUsize::new(0));
        let guard = ctx.registry.subscribe(&canonical);
        let pushing = ctx.succession.enter_push(Arc::clone(guard.ring()), 0);
        let res = push_loop_with(
            &canonical,
            &ctx.registry,
            &mut server,
            wire_serve::rev::Rev::V3,
            0,
            guard,
            &ctx.shutdown,
            &ctx.succession,
            &ctx.detect_workers,
            pushing,
            ctx.deadlines,
            |_s, _t| Ok(()),
            counting_einval_setter(&hits),
        );
        assert!(
            res.is_ok(),
            "push_loop_with must return Ok(()) on peer-closed read timeout EINVAL; got {res:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "read timeout EINVAL mock must be exercised"
        );
    }

    // (3) Open live peer: `InvalidInput` still propagates as `Err`.
    {
        let (_client, mut server) = UnixStream::pair().unwrap();
        let guard = ctx.registry.subscribe(&canonical);
        let pushing = ctx.succession.enter_push(Arc::clone(guard.ring()), 0);
        let err = push_loop_with(
            &canonical,
            &ctx.registry,
            &mut server,
            wire_serve::rev::Rev::V3,
            0,
            guard,
            &ctx.shutdown,
            &ctx.succession,
            &ctx.detect_workers,
            pushing,
            ctx.deadlines,
            |_s, _t| Err(einval_err()),
            UnixStream::set_read_timeout,
        )
        .expect_err("push_loop_with must propagate InvalidInput on open socket");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
