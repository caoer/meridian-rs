#!/usr/bin/env python3
"""Benchmark a real `mrd` registry daemon on a copy of the sessions corpus.

Starts an isolated `mrd daemon` against a copy of `home-wiki-sessions` (~391k
files, ~325k in the hash domain), drives it over persistent v3 NDJSON Unix
sockets at the fleet's request mix (~44 req/s), verifies post-load content
equality against a fresh daemon rebuilt from scratch on the same tree, and
prints the acceptance table for the engine warm path:

  1. Read of a card written 100 ms earlier while puts land at fleet rate (p95
     wall, daemon-side `meta.duration_us`)
  2. `warm.build` after a 1-file edit (`walk` daemon-side `meta.duration_us`
     plus `slow op` `warm.build` phase when logged)
  3. `sql.store.wait.timeout` lines (and concurrent `sql` latency under writes)
  4. `memo.wait` max (from daemon `slow op` ledger lines)
  5. `slow op` lines over 5 s (count, per-op breakdown, last-20 log ratio)
  6. `check_write` p95 with ongoing puts (target < 50 ms)
  7. Currency floor sweeps (`currency.floor.*` count via `MRD_TIMING`, broken
     down by trigger)
  8. Content equality after load (named reads + SQL vs a fresh scratch daemon)

Also inspects and prints kernel watcher state (`kernel watcher start failed`,
active inotify watch count from `/proc/<pid>/fdinfo/*`, host `max_user_watches`)
and host load (`load1/nproc`, CPU busy%, steal%, `MemAvailable`) beside every
measurement phase.

One command through `heavy` (staying on ZT's own bare metals):

    heavy --not 'cos-*' --mem 16 tools/warm-bench.py

Never touches the live `/Users/Shared/projects/home-wiki-sessions` tree. When
`--corpus` is not given, caches a shallow clone from `git.0xdao.app` under
`$HOME/.cache/mrd-warm-bench/sessions-shallow` and copies it into `$TMPDIR` for
each run (cleaned up on exit).
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import queue
import random
import re
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from pathlib import Path

DEFAULT_REPO_URL = "ssh://git@git.0xdao.app:2222/caoer115/home-wiki-sessions.git"
DEFAULT_RESIDENCY_HOST_BYTES = 40 * 1024 * 1024 * 1024  # 40 GiB (matches ag-2 / mia-2)
NUM_BENCH_CARDS = 16
BENCH_DIR_REL = "agents/warm-bench"

SLOW_OP_RE = re.compile(
    r"^registry: slow op (?P<op>\S+) duration_us=(?P<dur>\d+) "
    r"started_unix_ms=(?P<start>\d+) on (?P<ws>\S+)"
    r"(?:.*?) phases_us\[(?P<phases>[^\]]*)\]"
)
PHASE_PAIR_RE = re.compile(r"([A-Za-z0-9_.-]+)=(\d+)(?:x(\d+))?")
TIMING_LINE_RE = re.compile(
    r"^mrd-timing cmd=(?P<cmd>\S+) who=\S+ phase=(?P<phase>\S+) us=(?P<us>\d+)$"
)
# wire-serve `acquire_write_lock`: "... (held 1.2 s so far by this process's detect)".
BUSY_HOLDER_RE = re.compile(
    r"held (?P<held>[\d.]+) s so far by this process's (?P<holder>[^)]+)\)"
)


def log(msg: str) -> None:
    ts = time.strftime("%H:%M:%S", time.gmtime())
    print(f"[warm-bench {ts}] {msg}", file=sys.stderr, flush=True)


def pctl(values: list[float], q: float) -> float:
    if not values:
        return float("nan")
    s = sorted(values)
    idx = (len(s) - 1) * q
    lo = int(idx)
    hi = min(lo + 1, len(s) - 1)
    return s[lo] + (s[hi] - s[lo]) * (idx - lo)


def fmt_ms(us_values: list[int]) -> str:
    if not us_values:
        return "n/a (n=0)"
    ms = [v / 1000.0 for v in us_values]
    return (
        f"p50={pctl(ms, 0.50):.1f} ms, p95={pctl(ms, 0.95):.1f} ms, "
        f"max={max(ms):.1f} ms (n={len(ms)})"
    )


def stats_ms(us_values: list[int]) -> dict[str, float | int | None]:
    if not us_values:
        return {"n": 0, "p50_ms": None, "p95_ms": None, "max_ms": None, "mean_ms": None}
    ms = [v / 1000.0 for v in us_values]
    return {
        "n": len(ms),
        "p50_ms": round(pctl(ms, 0.50), 2),
        "p95_ms": round(pctl(ms, 0.95), 2),
        "max_ms": round(max(ms), 2),
        "mean_ms": round(statistics.fmean(ms), 2),
    }


def render_lock_section(pb: dict) -> list[str]:
    """The load's shape, who held write.lock at each refused put, every
    `flock.hold.*` by op, `sql` by phase, and the seat-style hold if run."""
    sched = pb.get("scheduled_counts", {})
    window = pb.get("window_s") or 0
    out = [
        "",
        "### Write door: load shape, holders, holds (Phase B)",
        "",
        f"- Puts: open-loop, {sched.get('splice', 0)} scheduled over {window:.0f} s "
        f"({sched.get('splice', 0) / max(window, 1):.1f}/s, fixed arrival times), "
        f"{pb.get('put_workers', '?')} put workers (a put waits for a free worker, never for the one before it), "
        f"`force: true` frontmatter upsert on {NUM_BENCH_CARDS} cards round-robin, 90 s socket timeout; "
        + (
            f"busy hold {pb['put_busy_hold_s']:.0f} s per put (ccc-statusd PR 2500 retry)."
            if pb.get("put_busy_hold_s")
            else "no retry: a `workspace_busy` answer is counted refused."
        ),
    ]
    holders = pb.get("busy_holders") or {}
    if holders:
        held = pb.get("busy_holder_held_s") or []
        parts = ", ".join(f"`{k}` {v}" for k, v in sorted(holders.items(), key=lambda kv: -kv[1]))
        held_note = (
            f"; hold age at refusal p50={pctl(held, 0.5):.2f} s, p95={pctl(held, 0.95):.2f} s, max={max(held):.2f} s (n={len(held)})"
            if held
            else ""
        )
        out.append(f"- Holder named by each refused put attempt: {parts}{held_note}")
    else:
        out.append("- Holder named by each refused put attempt: none refused")
    if pb.get("put_busy_hold_s"):
        oc = pb.get("put_hold_outcomes") or {}
        out.append(
            f"- Puts that met a busy door: carried {oc.get('carried', 0)}, still refused to the caller {oc.get('refused', 0)}; "
            f"wait {fmt_ms(pb.get('put_hold_waited_us') or [])}; refused attempts per such put "
            f"p50={pctl(pb.get('put_hold_attempts') or [0], 0.5):.0f}, max={max(pb.get('put_hold_attempts') or [0])}"
        )
    holds = (pb.get("timing") or {}).get("flock_holds_us") or {}
    if holds:
        out.extend(["", "| write.lock hold (`cmd:phase`) | n | p50 | p95 | max | sum |", "|---|---|---|---|---|---|"])
        for key, vals in sorted(holds.items(), key=lambda kv: -sum(kv[1])):
            st = stats_ms(vals)
            out.append(
                f"| `{key}` | {st['n']} | {st['p50_ms']:.1f} ms | {st['p95_ms']:.1f} ms | {st['max_ms']:.1f} ms | {sum(vals) / 1e6:.2f} s |"
            )
    sqlp = (pb.get("timing") or {}).get("sql_phase_us") or {}
    if sqlp:
        out.extend(["", "| `sql` phase | n | p50 | p95 | max | sum |", "|---|---|---|---|---|---|"])
        for key, vals in sorted(sqlp.items(), key=lambda kv: -sum(kv[1]))[:12]:
            st = stats_ms(vals)
            out.append(
                f"| `{key}` | {st['n']} | {st['p50_ms']:.1f} ms | {st['p95_ms']:.1f} ms | {st['max_ms']:.1f} ms | {sum(vals) / 1e6:.2f} s |"
            )
    return out


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def git_head_sha(root: Path) -> str:
    p = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--short=8", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    return p.stdout.strip() if p.returncode == 0 else "unknown"


def git_head_full_sha(root: Path) -> str:
    p = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    return p.stdout.strip() if p.returncode == 0 else ""


def build_mrd(root: Path) -> Path:
    mrd_bin = root / "target" / "release" / "mrd"
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "8")
    full_sha = git_head_full_sha(root)
    if full_sha:
        env.setdefault("MRD_BUILD_SHA", full_sha)
    log("building release mrd binary (cargo build --locked --release -p mrd)...")
    t0 = time.monotonic()
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "-p", "mrd"],
        cwd=str(root),
        env=env,
        check=True,
    )
    log(f"built {mrd_bin} in {time.monotonic() - t0:.1f}s")
    return mrd_bin


def ensure_not_live_sessions(path: Path) -> None:
    resolved = path.resolve()
    forbidden = [Path("/Users/Shared/projects/home-wiki-sessions")]
    try:
        p = subprocess.run(
            ["cccd", "sessions-root"], capture_output=True, text=True, check=False
        )
        if p.returncode == 0 and p.stdout.strip():
            forbidden.append(Path(p.stdout.strip()))
    except OSError:
        pass
    for bad in forbidden:
        try:
            bad_res = bad.resolve()
        except OSError:
            continue
        if resolved == bad_res or bad_res in resolved.parents:
            raise RuntimeError(
                f"refusing to run against live sessions tree: {resolved} (matches {bad_res})"
            )


def read_cpu_ticks() -> tuple[int, int, int] | None:
    """Return (total, idle+iowait, steal) jiffies from /proc/stat."""
    try:
        with open("/proc/stat") as f:
            parts = f.readline().split()
        if len(parts) < 9 or parts[0] != "cpu":
            return None
        vals = [int(x) for x in parts[1:]]
        idle = vals[3] + vals[4]
        steal = vals[7]
        total = sum(vals)
        return total, idle, steal
    except OSError:
        return None


def read_mem_avail_gib() -> float | None:
    try:
        with open("/proc/meminfo") as f:
            for ln in f:
                if ln.startswith("MemAvailable:"):
                    return round(int(ln.split()[1]) / (1024.0 * 1024.0), 1)
    except OSError:
        pass
    return None


def host_load_snapshot(prev_cpu: tuple[int, int, int] | None = None) -> dict[str, object]:
    nproc = os.cpu_count() or 1
    load1, load5, load15 = os.getloadavg()
    now_cpu = read_cpu_ticks()
    busy_pct: float | None = None
    steal_pct: float | None = None
    if prev_cpu is not None and now_cpu is not None:
        dt = now_cpu[0] - prev_cpu[0]
        if dt > 0:
            di = now_cpu[1] - prev_cpu[1]
            ds = now_cpu[2] - prev_cpu[2]
            busy_pct = round(100.0 * (dt - di) / dt, 1)
            steal_pct = round(100.0 * ds / dt, 1)
    return {
        "nproc": nproc,
        "load1": round(load1, 2),
        "load5": round(load5, 2),
        "load15": round(load15, 2),
        "load1_per_cpu": round(load1 / nproc, 2),
        "cpu_busy_pct": busy_pct,
        "steal_pct": steal_pct,
        "mem_avail_gib": read_mem_avail_gib(),
    }


def fmt_host_load(snap: dict[str, object]) -> str:
    parts = [
        f"load={snap['load1']}/{snap['nproc']} ({snap['load1_per_cpu']}/cpu)",
    ]
    if snap.get("cpu_busy_pct") is not None:
        parts.append(f"busy={snap['cpu_busy_pct']}%")
    if snap.get("steal_pct") is not None:
        parts.append(f"steal={snap['steal_pct']}%")
    if snap.get("mem_avail_gib") is not None:
        parts.append(f"mem_avail={snap['mem_avail_gib']} GiB")
    return ", ".join(parts)


def inspect_watcher(pid: int, log_path: Path) -> dict[str, object]:
    """Check daemon log for watcher failures and count active inotify watches."""
    watcher_errors: list[str] = []
    try:
        for ln in log_path.read_text(errors="replace").splitlines():
            if "kernel watcher start failed" in ln or "watcher" in ln.lower() and "failed" in ln.lower():
                watcher_errors.append(ln.strip())
    except OSError:
        pass

    inotify_fds = 0
    inotify_watches = 0
    fd_dir = Path(f"/proc/{pid}/fd")
    fdinfo_dir = Path(f"/proc/{pid}/fdinfo")
    try:
        for entry in fd_dir.iterdir():
            try:
                target = os.readlink(entry)
            except OSError:
                continue
            if "anon_inode:inotify" in target:
                inotify_fds += 1
                try:
                    with open(fdinfo_dir / entry.name) as fi:
                        for ln in fi:
                            if ln.startswith("inotify wd:"):
                                inotify_watches += 1
                except OSError:
                    pass
    except OSError:
        pass

    def read_sysctl(p: str) -> int | None:
        try:
            return int(Path(p).read_text().strip())
        except (OSError, ValueError):
            return None

    max_watches = read_sysctl("/proc/sys/fs/inotify/max_user_watches")
    max_instances = read_sysctl("/proc/sys/fs/inotify/max_user_instances")
    watcher_up = (len(watcher_errors) == 0) and (inotify_watches > 0)
    return {
        "watcher_up": watcher_up,
        "inotify_fds": inotify_fds,
        "inotify_watches": inotify_watches,
        "max_user_watches": max_watches,
        "max_user_instances": max_instances,
        "watcher_errors": watcher_errors[:5],
    }


def prepare_corpus_copy(
    source_corpus: Path | None,
    repo_url: str,
    cache_dir: Path,
    work_ws: Path,
    refresh: bool,
    reuse_copy: bool = False,
) -> dict[str, object]:
    """Create a fresh isolated copy of the sessions corpus at `work_ws` (or reuse cached copy in place)."""
    t0 = time.monotonic()
    if source_corpus is not None:
        ensure_not_live_sessions(source_corpus)
        if not source_corpus.is_dir():
            raise RuntimeError(f"--corpus directory does not exist: {source_corpus}")
        base_dir = source_corpus.resolve()
        corpus_origin = str(base_dir)
    else:
        cache_dir.mkdir(parents=True, exist_ok=True)
        lock_path = cache_dir / "mirror.lock"
        base_dir = cache_dir / "sessions-shallow"
        ready = base_dir / ".warm-bench-ready"
        with open(lock_path, "w") as lf:
            fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
            if refresh and base_dir.exists():
                log(f"refreshing cached shallow clone at {base_dir}")
                shutil.rmtree(base_dir)
            if not ready.exists():
                tmp_clone = cache_dir / f"sessions-shallow.tmp.{os.getpid()}"
                if tmp_clone.exists():
                    shutil.rmtree(tmp_clone)
                if base_dir.exists():
                    shutil.rmtree(base_dir)
                cloned = False
                local_sessions = Path("/Users/Shared/projects/home-wiki-sessions")
                if repo_url == DEFAULT_REPO_URL and (local_sessions / ".git").exists():
                    log(f"local read-only shallow clone from {local_sessions} into {base_dir}...")
                    res = subprocess.run(
                        [
                            "git",
                            "clone",
                            "--depth=1",
                            "--single-branch",
                            "--no-hardlinks",
                            f"file://{local_sessions}",
                            str(tmp_clone),
                        ],
                        check=False,
                    )
                    if res.returncode == 0:
                        cloned = True
                    elif tmp_clone.exists():
                        shutil.rmtree(tmp_clone, ignore_errors=True)
                if not cloned:
                    log(f"shallow-cloning {repo_url} into {base_dir} (one-time host cache)...")
                    env = os.environ.copy()
                    env.setdefault(
                        "GIT_SSH_COMMAND",
                        "ssh -o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new",
                    )
                    subprocess.run(
                        [
                            "git",
                            "clone",
                            "--depth=1",
                            "--single-branch",
                            repo_url,
                            str(tmp_clone),
                        ],
                        env=env,
                        check=True,
                    )
                tmp_clone.rename(base_dir)
                ready.write_text(time.strftime("%Y-%m-%dT%H:%M:%SZ\n", time.gmtime()))
                log(f"shallow clone cached in {time.monotonic() - t0:.1f}s")
            else:
                log(f"reusing cached shallow clone at {base_dir}")
        corpus_origin = repo_url

    t_cp = time.monotonic()
    if reuse_copy:
        ensure_not_live_sessions(base_dir)
        active_ws = base_dir
        for stale in (active_ws / BENCH_DIR_REL, active_ws / ".meridian"):
            if stale.exists():
                shutil.rmtree(stale)
        (active_ws / ".git").mkdir(exist_ok=True)
        log(f"reusing isolated cached copy in place at {active_ws} (0s copy)")
    else:
        active_ws = work_ws
        log(f"copying corpus into isolated workspace {active_ws}...")
        cp_ok = False
        try:
            subprocess.run(["cp", "-al", str(base_dir), str(active_ws)], check=True, stderr=subprocess.PIPE)
            cp_ok = True
        except subprocess.CalledProcessError:
            if active_ws.exists():
                shutil.rmtree(active_ws, ignore_errors=True)
        if not cp_ok:
            subprocess.run(
                ["cp", "-a", "--reflink=auto", str(base_dir), str(active_ws)],
                check=True,
            )
        for dot_dir in (".git", ".meridian"):
            dp = active_ws / dot_dir
            if dp.exists():
                shutil.rmtree(dp)
        (active_ws / ".git").mkdir(exist_ok=True)
        ready_copy = active_ws / ".warm-bench-ready"
        if ready_copy.exists():
            ready_copy.unlink()
        log(f"corpus copy ready in {time.monotonic() - t_cp:.1f}s (hardlink={cp_ok})")

    # Seed dedicated bench cards inside the hash domain.
    bench_dir = active_ws / BENCH_DIR_REL
    bench_dir.mkdir(parents=True, exist_ok=True)
    bench_cards: list[str] = []
    for i in range(NUM_BENCH_CARDS):
        rel = f"{BENCH_DIR_REL}/card-{i:02d}.md"
        (active_ws / rel).write_text(
            "---\n"
            "type: agent\n"
            "tags: [type/agent]\n"
            'bench_seq: "0"\n'
            "---\n"
            "## Memo\n\n"
            "## Todo\n\n"
            "## Notes\n\n"
            "bench\n\n"
            "## Handoff\n"
        )
        bench_cards.append(rel)
    ext_touch = f"{BENCH_DIR_REL}/ext-touch.md"
    (active_ws / ext_touch).write_text(
        "---\ntype: agent\ntags: [type/agent]\n---\n## Notes\n\next-0\n"
    )

    # Pick steady existing cards (never mutated during the bench) as read controls.
    # Use os.scandir and stop immediately at 32 hits instead of sorting 100k+ agent dirs.
    steady_cards: list[str] = []
    agents_dir = active_ws / "agents"
    if agents_dir.is_dir():
        with os.scandir(agents_dir) as it:
            for entry in it:
                if entry.name == "warm-bench" or not entry.is_dir(follow_symlinks=False):
                    continue
                cand = Path(entry.path) / f"{entry.name}.md"
                if cand.is_file():
                    steady_cards.append(str(cand.relative_to(active_ws)))
                    if len(steady_cards) >= 32:
                        break
    if not steady_cards:
        steady_cards = list(bench_cards)

    return {
        "ws": active_ws,
        "origin": corpus_origin,
        "md_files": None,
        "bench_cards": bench_cards,
        "steady_cards": steady_cards,
        "ext_touch": ext_touch,
        "copy_s": round(time.monotonic() - t_cp, 1),
    }


def admin_rpc(sock_path: Path, req: dict, timeout: float = 10.0) -> dict:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall((json.dumps(req, separators=(",", ":")) + "\n").encode())
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            if b"\n" in chunk:
                break
        line = buf.split(b"\n", 1)[0].decode()
        return json.loads(line)


class V3Conn:
    """Persistent v3 NDJSON Unix-socket connection to `mrd daemon`."""

    def __init__(self, sock_path: Path, ws: Path, timeout: float = 90.0):
        self.sock_path = sock_path
        self.ws = ws
        self.timeout = timeout
        self._id = 0
        self._sock: socket.socket | None = None
        self._rfile = None
        self._connect()

    def _connect(self) -> None:
        self.close()
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(str(self.sock_path))
        self._sock = s
        self._rfile = s.makefile("rb")
        hello = {
            "op": "hello",
            "proto": 1,
            "contract": "v3",
            "workspace": str(self.ws),
        }
        resp = self._roundtrip(hello)
        if not resp.get("ok"):
            raise RuntimeError(f"v3 hello failed: {resp}")

    def _roundtrip(self, payload: dict) -> dict:
        assert self._sock is not None and self._rfile is not None
        raw = (json.dumps(payload, separators=(",", ":")) + "\n").encode()
        self._sock.sendall(raw)
        line = self._rfile.readline()
        if not line:
            raise ConnectionError("daemon closed socket without a response")
        return json.loads(line.decode())

    def call(self, op_obj: dict) -> tuple[dict, float]:
        self._id += 1
        req = {"id": self._id, **op_obj}
        t0 = time.perf_counter()
        try:
            resp = self._roundtrip(req)
        except (OSError, ConnectionError):
            self._connect()
            t0 = time.perf_counter()
            resp = self._roundtrip(req)
        return resp, (time.perf_counter() - t0) * 1_000_000.0

    def close(self) -> None:
        if self._rfile is not None:
            try:
                self._rfile.close()
            except OSError:
                pass
            self._rfile = None
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None


def proc_mem_mib(pid: int) -> dict[str, float]:
    out: dict[str, float] = {}
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                k, _, v = line.partition(":")
                if k in ("VmRSS", "VmSwap", "VmHWM"):
                    out[k] = round(int(v.split()[0]) / 1024.0, 1)
    except OSError:
        pass
    return out


def proc_cpu_seconds(pid: int) -> float | None:
    """Process user+sys CPU seconds across all threads from `/proc/<pid>/stat`."""
    try:
        clk_tck = os.sysconf("SC_CLK_TCK")
        with open(f"/proc/{pid}/stat") as f:
            rest = f.read().rsplit(")", 1)[1].split()
        return (int(rest[11]) + int(rest[12])) / float(clk_tck)
    except (OSError, IndexError, ValueError):
        return None


def parse_daemon_log_slice(log_path: Path, start_offset: int) -> dict[str, object]:
    with open(log_path, "rb") as f:
        f.seek(start_offset)
        text = f.read().decode("utf-8", errors="replace")
    lines = [ln for ln in text.splitlines() if ln.strip()]
    slow_lines = [ln for ln in lines if ln.startswith("registry: slow op ")]
    last_20 = lines[-20:]
    last_20_slow = sum(1 for ln in last_20 if ln.startswith("registry: slow op "))

    by_op: Counter[str] = Counter()
    phase_samples: dict[str, list[int]] = {}
    phase_counts: Counter[str] = Counter()

    for ln in slow_lines:
        m = SLOW_OP_RE.match(ln)
        if not m:
            continue
        by_op[m.group("op")] += 1
        phases_str = m.group("phases")
        for pm in PHASE_PAIR_RE.finditer(phases_str):
            name = pm.group(1)
            us = int(pm.group(2))
            cnt = int(pm.group(3)) if pm.group(3) else 1
            phase_samples.setdefault(name, []).append(us)
            phase_counts[name] += cnt

    return {
        "total_lines": len(lines),
        "slow_op_count": len(slow_lines),
        "slow_op_by_op": dict(by_op),
        "last_20_lines": len(last_20),
        "last_20_slow": last_20_slow,
        "phase_samples_us": phase_samples,
        "phase_counts": dict(phase_counts),
        "sample_slow_lines": slow_lines[:5],
    }


def parse_timing_log_slice(timing_path: Path, start_offset: int) -> dict[str, object]:
    """Parse MRD_TIMING sink lines for currency.floor.* / door.floor.* counts."""
    currency_floor_by_trigger: Counter[str] = Counter()
    door_floor_by_trigger: Counter[str] = Counter()
    currency_floor_us: list[int] = []
    currency_vouched = 0
    door_vouched = 0
    # Every write.lock hold (`flock.hold.*`) by the op that held it, and every
    # phase of `sql`, so a refused put and a slow sql can be read against them.
    flock_holds_us: dict[str, list[int]] = {}
    sql_phase_us: dict[str, list[int]] = {}

    if timing_path.is_file():
        with open(timing_path, "rb") as f:
            f.seek(start_offset)
            text = f.read().decode("utf-8", errors="replace")
        for ln in text.splitlines():
            m = TIMING_LINE_RE.match(ln)
            if not m:
                continue
            phase = m.group("phase")
            us = int(m.group("us"))
            cmd = m.group("cmd")
            if phase.startswith("flock.hold."):
                flock_holds_us.setdefault(f"{cmd}:{phase}", []).append(us)
            if cmd == "sql":
                sql_phase_us.setdefault(phase, []).append(us)
            if phase.startswith("currency.floor."):
                currency_floor_by_trigger[phase[len("currency.floor.") :]] += 1
                currency_floor_us.append(us)
            elif phase == "currency.vouched":
                currency_vouched += 1
            elif phase.startswith("door.floor."):
                door_floor_by_trigger[phase[len("door.floor.") :]] += 1
            elif phase == "door.vouched":
                door_vouched += 1

    return {
        "currency_floor_total": sum(currency_floor_by_trigger.values()),
        "currency_floor_by_trigger": dict(currency_floor_by_trigger),
        "currency_floor_us": currency_floor_us,
        "currency_vouched": currency_vouched,
        "door_floor_total": sum(door_floor_by_trigger.values()),
        "door_floor_by_trigger": dict(door_floor_by_trigger),
        "door_vouched": door_vouched,
        "flock_holds_us": flock_holds_us,
        "sql_phase_us": sql_phase_us,
    }


def resolve_mrd_cmd(mrd_bin: Path) -> tuple[list[str], str]:
    """Return (argv_prefix, version_string) to execute `mrd_bin`.

    On NixOS hosts without nix-ld, a CI-published Debian-linked `mrd` binary
    fails direct exec with exit 127 because `/lib64/ld-linux-x86-64.so.2` is a
    stub. Fall back transparently to invoking it via the host's glibc dynamic
    linker with glibc + gcc lib dirs from `/nix/store`.
    """
    p = subprocess.run([str(mrd_bin), "--version"], capture_output=True, text=True, check=False)
    if p.returncode == 0 and p.stdout.strip():
        return [str(mrd_bin)], p.stdout.strip()

    # Fallback: locate host glibc ld-linux and libstdc++/libgcc_s in /nix/store.
    ld_candidates = sorted(Path("/nix/store").glob("*-glibc-*/lib/ld-linux-x86-64.so.2"), reverse=True)
    gcc_lib_dirs = sorted(
        (d for d in Path("/nix/store").glob("*-gcc-*-lib/lib") if (d / "libstdc++.so.6").is_file()),
        reverse=True,
    )
    for ld_so in ld_candidates:
        glibc_lib = ld_so.parent
        for gcc_lib in gcc_lib_dirs:
            prefix = [str(ld_so), "--library-path", f"{glibc_lib}:{gcc_lib}", str(mrd_bin)]
            t = subprocess.run([*prefix, "--version"], capture_output=True, text=True, check=False)
            if t.returncode == 0 and t.stdout.strip():
                log(f"executing {mrd_bin.name} via NixOS glibc loader ({ld_so})")
                return prefix, t.stdout.strip()

    raise RuntimeError(
        f"cannot execute {mrd_bin} --version (rc={p.returncode}, stderr={p.stderr.strip()!r})"
    )


def start_daemon(
    mrd_cmd: list[str],
    run_dir: Path,
    runtime_dir: Path,
    ws: Path,
    residency_host_bytes: str,
    enable_timing: bool = True,
    xdg_override: Path | None = None,
) -> tuple[subprocess.Popen, Path, Path, Path]:
    home = run_dir / "home"
    xdg = xdg_override if xdg_override is not None else (run_dir / "xdg")
    (home / ".config").mkdir(parents=True, exist_ok=True)
    xdg.mkdir(parents=True, exist_ok=True)
    if xdg_override is not None:
        # Clean per-build parsed cache and registry state while keeping checkpoint-v2 + sql.duckdb.
        reg_dir = xdg / "meridian" / "registry"
        for sub in ("backing", "state.json", "socket"):
            p = reg_dir / sub
            if p.is_dir():
                shutil.rmtree(p, ignore_errors=True)
            elif p.exists():
                p.unlink(missing_ok=True)
        mer_dir = xdg / "meridian"
        if mer_dir.is_dir():
            for p in mer_dir.glob("*/parsed-v1"):
                shutil.rmtree(p, ignore_errors=True)
    runtime_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime_dir, 0o700)

    meridian_md = home / "MERIDIAN.md"
    meridian_md.write_text(
        "---\n"
        "type: meridian-config\n"
        "version: 1\n"
        "---\n\n"
        "# Warm bench config\n\n"
        "## Roots\n\n"
        "```meridian-mount\n"
        "name: home-wiki-sessions\n"
        f"path: {ws}\n"
        "primary: true\n"
        "alias: sessions\n"
        "```\n"
    )

    timing_path = run_dir / "timing.log"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home),
        "XDG_CACHE_HOME": str(xdg),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_RUNTIME_DIR": str(runtime_dir),
        "MERIDIAN_CONFIG": str(meridian_md),
        "MRD_DRAIN_COLD_BUILDS": "30",
        "LANG": "C.UTF-8",
    }
    if enable_timing:
        env["MRD_TIMING"] = str(timing_path)
    if residency_host_bytes != "auto":
        env["MRD_RESIDENCY_HOST_BYTES"] = residency_host_bytes

    log_path = run_dir / "daemon.log"
    log_file = open(log_path, "ab", buffering=0)
    proc = subprocess.Popen(
        [*mrd_cmd, "daemon"],
        cwd=str(ws),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=log_file,
        stderr=log_file,
    )

    sock_pointer = xdg / "meridian" / "registry" / "socket"
    deadline = time.monotonic() + 30.0
    sock_path: Path | None = None
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            tail = log_path.read_text(errors="replace")[-1000:]
            raise RuntimeError(f"mrd daemon exited early ({proc.returncode}):\n{tail}")
        if sock_pointer.is_file():
            raw = sock_pointer.read_text().strip()
            if raw:
                cand = Path(raw)
                if cand.exists():
                    try:
                        if admin_rpc(cand, {"op": "ping"}, timeout=2.0).get("status") == "pong":
                            sock_path = cand
                            break
                    except OSError:
                        pass
        time.sleep(0.1)

    if sock_path is None:
        proc.terminate()
        raise RuntimeError(f"mrd daemon did not answer ping within 30s; log: {log_path}")

    reg = admin_rpc(sock_path, {"op": "register", "path": str(ws)}, timeout=30.0)
    if reg.get("status") != "registered":
        proc.terminate()
        raise RuntimeError(f"register failed: {reg}")
    log(f"daemon pid={proc.pid} serving on {sock_path}")
    return proc, sock_path, log_path, timing_path


def stop_daemon(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=20)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    except OSError:
        pass


def make_splice_req(rel_path: str, seq: int) -> dict:
    return {
        "op": "splice",
        "path": rel_path,
        "actor": "warm-bench",
        "now": "2026-12-25T05:00:00Z",
        "force": True,
        "edits": [
            {
                "target": {"fm_key": "bench_seq"},
                "edit": {"put": {"at": "upsert", "text": str(seq)}},
            }
        ],
    }


def make_check_write_req(ws: Path, rel_path: str) -> dict:
    return {
        "op": "check_write",
        "path": rel_path,
        "target": str(ws / rel_path),
        "actor": "warm-bench",
        "now": "2026-12-25T05:00:00Z",
        "edits": [
            {
                "op": "replace",
                "at": [{"h": "Notes"}],
                "find": "bench",
                "body": "bench",
            }
        ],
    }


def run_phase_a_warm_build(
    sock_path: Path,
    ws: Path,
    log_path: Path,
    timing_path: Path,
    card_rel: str,
    iters: int,
) -> dict[str, object]:
    """Isolated 1-file edit -> `walk` to measure `warm.build` directly."""
    log(f"Phase A: measuring warm.build after a 1-file edit ({iters} iterations)...")
    conn = V3Conn(sock_path, ws, timeout=180.0)
    # Ensure warm at current generation first.
    resp, _ = conn.call({"op": "walk", "path": card_rel, "down": False, "depth": 1})
    if not resp.get("ok"):
        raise RuntimeError(f"pre-Phase-A walk failed: {resp}")

    cpu_before = read_cpu_ticks()
    log_offset = log_path.stat().st_size
    timing_offset = timing_path.stat().st_size if timing_path.is_file() else 0
    walk_daemon_us: list[int] = []
    splice_daemon_us: list[int] = []
    for i in range(1, iters + 1):
        time.sleep(0.25)
        s_resp, s_wall = conn.call(make_splice_req(card_rel, 1000 + i))
        if not s_resp.get("ok"):
            raise RuntimeError(f"Phase A splice {i} failed: {s_resp}")
        s_us = int(s_resp.get("meta", {}).get("duration_us", int(s_wall)))
        splice_daemon_us.append(s_us)

        w_resp, w_wall = conn.call({"op": "walk", "path": card_rel, "down": False, "depth": 1})
        if not w_resp.get("ok"):
            raise RuntimeError(f"Phase A walk {i} failed: {w_resp}")
        w_us = int(w_resp.get("meta", {}).get("duration_us", int(w_wall)))
        walk_daemon_us.append(w_us)
        log(f"  iter {i}/{iters}: splice={s_us/1000.0:.1f} ms, walk(warm.build)={w_us/1000.0:.1f} ms")

    conn.close()
    load_snap = host_load_snapshot(cpu_before)
    log_stats = parse_daemon_log_slice(log_path, log_offset)
    timing_stats = parse_timing_log_slice(timing_path, timing_offset)
    return {
        "iters": iters,
        "splice_daemon_us": splice_daemon_us,
        "walk_after_1edit_daemon_us": walk_daemon_us,
        "host_load": load_snap,
        "log": log_stats,
        "timing": timing_stats,
    }


class SubWatcher:
    """Keep a live v3 `sub` subscription open so `ring.rs` primes its watch baseline."""

    def __init__(self, sock_path: Path, ws: Path):
        self.conn = V3Conn(sock_path, ws, timeout=180.0)
        resp, _ = self.conn.call({"op": "sub"})
        if not resp.get("ok"):
            self.conn.close()
            raise RuntimeError(f"v3 sub failed: {resp}")
        self._stop = threading.Event()
        assert self.conn._sock is not None
        self.conn._sock.settimeout(0.5)
        self._thread = threading.Thread(target=self._drain, daemon=True)
        self._thread.start()

    def _drain(self) -> None:
        assert self.conn._rfile is not None
        while not self._stop.is_set():
            try:
                line = self.conn._rfile.readline()
                if not line:
                    break
            except TimeoutError:
                continue
            except OSError:
                break

    def close(self) -> None:
        self._stop.set()
        self.conn.close()
        self._thread.join(timeout=2.0)


def run_phase_a2_ext_edit_settle(
    sock_path: Path,
    ws: Path,
    log_path: Path,
    card_rel: str,
    ext_rel: str,
    iters: int,
) -> dict[str, object]:
    """External disk edit (without mrd) -> memo advance -> put (`ring.rs` settle/leaf_view)."""
    log(f"Phase A2: measuring external-edit-before-put settle ({iters} iterations, live sub watcher)...")
    conn = V3Conn(sock_path, ws, timeout=180.0)
    ext_path = ws / ext_rel
    log_offset = log_path.stat().st_size
    splice_daemon_us: list[int] = []
    probe_daemon_us: list[int] = []
    splice_busy = 0

    for i in range(1, iters + 1):
        # 1. External edit without mrd.
        ext_path.write_text(
            f"---\ntype: agent\ntags: [type/agent]\n---\n## Notes\n\nsettle-{i}-{time.time_ns()}\n"
        )
        # 2. Let inotify deliver, then advance memo past the sub watcher baseline via `root` on the edited file.
        time.sleep(0.08)
        r_resp, _ = conn.call({"op": "root", "scope": ext_rel})
        if not r_resp.get("ok"):
            log(f"  settle iter {i}: root advance warning: {r_resp}")

        # 3. Fire `splice` (triggers ring.rs settle -> observation_at -> leaf_view under memo lock)
        #    and a concurrent `root` probe 10 ms later to measure memo contention (`memo.wait`).
        probe_res: list[int] = []

        def concurrent_probe() -> None:
            time.sleep(0.01)
            pc = V3Conn(sock_path, ws, timeout=120.0)
            try:
                pr, pw = pc.call({"op": "root"})
                if pr.get("ok"):
                    probe_res.append(int(pr.get("meta", {}).get("duration_us", int(pw))))
            except Exception:
                pass
            finally:
                pc.close()

        pt = threading.Thread(target=concurrent_probe, daemon=True)
        pt.start()
        s_resp, s_wall = conn.call(make_splice_req(card_rel, 50_000 + i))
        pt.join(timeout=125.0)
        if s_resp.get("ok"):
            s_us = int(s_resp.get("meta", {}).get("duration_us", int(s_wall)))
            splice_daemon_us.append(s_us)
            p_us = probe_res[0] if probe_res else 0
            if p_us:
                probe_daemon_us.append(p_us)
            log(
                f"  settle iter {i}/{iters}: splice={s_us/1000.0:.1f} ms"
                + (f", concurrent_root={p_us/1000.0:.1f} ms" if p_us else "")
            )
        else:
            code = str(s_resp.get("error", {}).get("code", "err"))
            if code == "workspace_busy":
                splice_busy += 1
            log(f"  settle iter {i}/{iters}: splice error={code} ({s_resp.get('error', {}).get('message', '')[:120]})")
        time.sleep(0.2)

    conn.close()
    log_stats = parse_daemon_log_slice(log_path, log_offset)
    return {
        "iters": iters,
        "splice_daemon_us": splice_daemon_us,
        "concurrent_probe_daemon_us": probe_daemon_us,
        "splice_workspace_busy": splice_busy,
        "log": log_stats,
    }


def run_phase_b_fleet_load(
    daemon_pid: int,
    sock_path: Path,
    ws: Path,
    log_path: Path,
    timing_path: Path,
    bench_cards: list[str],
    steady_cards: list[str],
    ext_touch_rel: str,
    duration_s: float,
    target_rps: float,
    sql_conns: int,
    read_after_write_ms: int,
    step1_only: bool,
    supports_sql_snapshot: bool = False,
    put_busy_hold_s: float = 0.0,
) -> dict[str, object]:
    """Concurrent fleet-rate load (~44 req/s) matching devstation-ag-2 mix.

    put_busy_hold_s > 0 sends each put the way a seat's put goes since
    ccc-statusd PR 2500 (registryclient busyRetry + BusyHold): the same frame
    again on `workspace_busy` only, after a jittered backoff from 2 ms doubling
    to 128 ms (500 ms once 2 s are spent), until the hold is spent.
    """
    scale = target_rps / 44.0
    put_rps = max(1.0, 4.0 * scale)
    steady_read_rps = max(1.0, 8.0 * scale)
    check_write_rps = max(1.0, 4.0 * scale)
    walk_rps = max(1.0, 4.0 * scale)
    mounts_rps = max(1.0, 16.0 * scale)
    sql_rps = 0.0 if step1_only else max(1.0, 4.0 * scale)

    log(
        f"Phase B: fleet-rate load for {duration_s:.0f}s "
        f"(target ~{target_rps:.0f} req/s: puts={put_rps:.1f}/s + raw-reads={put_rps:.1f}/s, "
        f"steady-reads={steady_read_rps:.1f}/s, check_write={check_write_rps:.1f}/s, "
        f"walk={walk_rps:.1f}/s, mounts={mounts_rps:.1f}/s, "
        f"sql={'off' if step1_only else f'{sql_rps:.1f}/s ({sql_conns} conns)'})..."
    )

    cpu_before = read_cpu_ticks()
    daemon_cpu_before = proc_cpu_seconds(daemon_pid)
    log_offset = log_path.stat().st_size
    timing_offset = timing_path.stat().st_size if timing_path.is_file() else 0
    t_phase_start = time.monotonic()
    stop_at = t_phase_start + duration_s
    stop_event = threading.Event()
    put_queue: queue.Queue[tuple[str, float]] = queue.Queue()
    write_queue: queue.Queue[tuple[str, float]] = queue.Queue()
    cw_queue: queue.Queue[tuple[str, float]] = queue.Queue()

    lock = threading.Lock()
    seq_counter = [20_000]
    metrics: dict[str, list[int]] = {
        "read_after_write_daemon_us": [],
        "read_after_write_open_us": [],
        "steady_read_daemon_us": [],
        "check_write_daemon_us": [],
        "check_write_open_us": [],
        "splice_daemon_us": [],
        "splice_open_us": [],
        "walk_daemon_us": [],
        "mounts_daemon_us": [],
        "sql_daemon_us": [],
        "sql_snapshot_daemon_us": [],
    }
    scheduled_counts: Counter[str] = Counter()
    sent_counts: Counter[str] = Counter()
    errors: Counter[str] = Counter()
    sql_lock_timeouts = [0]
    sql_snapshot_lock_timeouts = [0]
    sql_snapshot_states: Counter[str] = Counter()
    splice_workspace_busy = [0]
    # Who held write.lock at each refused put attempt, as the refusal names it.
    busy_holders: Counter[str] = Counter()
    busy_holder_held_s: list[float] = []
    # Per put under put_busy_hold_s: refusals before its outcome, time spent.
    put_hold_outcomes: Counter[str] = Counter()
    put_hold_waited_us: list[int] = []
    put_hold_attempts: list[int] = []
    total_ok = [0]

    def note_busy(message: str) -> None:
        m = BUSY_HOLDER_RE.search(message or "")
        with lock:
            if m:
                busy_holders[m.group("holder")] += 1
                busy_holder_held_s.append(float(m.group("held")))
            elif "holder unknown" in (message or ""):
                busy_holders["unknown-to-this-process"] += 1
            else:
                busy_holders["unparsed"] += 1

    def next_seq() -> int:
        with lock:
            seq_counter[0] += 1
            return seq_counter[0]

    def record(key: str, val_us: int) -> None:
        with lock:
            metrics[key].append(val_us)
            total_ok[0] += 1

    def inc_sched(kind: str) -> None:
        with lock:
            scheduled_counts[kind] += 1

    def inc_sent(kind: str) -> None:
        with lock:
            sent_counts[kind] += 1

    def record_err(kind: str, code: str) -> None:
        with lock:
            errors[f"{kind}:{code}"] += 1
            if kind == "sql" and code == "lock_timeout":
                sql_lock_timeouts[0] += 1
            elif kind == "sql_snapshot" and code == "lock_timeout":
                sql_snapshot_lock_timeouts[0] += 1
            elif kind == "splice" and code == "workspace_busy":
                splice_workspace_busy[0] += 1

    # Open-loop fixed-schedule arrival generators (never block on daemon latency).
    def open_loop_scheduler(kind: str, rps: float, q_out: queue.Queue[tuple[str, float]]) -> None:
        interval = 1.0 / rps
        idx = 0
        while True:
            t_sched = t_phase_start + idx * interval
            if t_sched >= stop_at:
                break
            now = time.monotonic()
            if t_sched > now:
                time.sleep(t_sched - now)
            card = bench_cards[idx % len(bench_cards)]
            idx += 1
            inc_sched(kind)
            q_out.put((card, t_sched))

    def put_worker() -> None:
        conn = V3Conn(sock_path, ws, timeout=90.0)
        delay_s = read_after_write_ms / 1000.0
        try:
            while not (stop_event.is_set() and put_queue.empty()):
                try:
                    card, t_sched = put_queue.get(timeout=0.2)
                except queue.Empty:
                    continue
                if time.monotonic() > stop_at + 15.0:
                    continue
                inc_sent("splice")
                seq = next_seq()
                try:
                    req = make_splice_req(card, seq)
                    t_first = time.monotonic()
                    resp, wall_us = conn.call(req)
                    refusals = 0
                    backoff = 0.002
                    while (
                        not resp.get("ok")
                        and resp.get("error", {}).get("code") == "workspace_busy"
                    ):
                        note_busy(str(resp.get("error", {}).get("message", "")))
                        refusals += 1
                        if put_busy_hold_s <= 0:
                            break
                        spent = time.monotonic() - t_first
                        wait = backoff / 2 + random.uniform(0, backoff / 2)
                        if spent + wait > put_busy_hold_s:
                            break
                        time.sleep(wait)
                        backoff = min(backoff * 2, 0.5 if spent > 2.0 else 0.128)
                        resp, wall_us = conn.call(req)
                    if put_busy_hold_s > 0 and refusals:
                        with lock:
                            put_hold_outcomes["carried" if resp.get("ok") else "refused"] += 1
                            put_hold_waited_us.append(int((time.monotonic() - t_first) * 1_000_000))
                            put_hold_attempts.append(refusals)
                    done_ts = time.monotonic()
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        open_us = max(d_us, int((done_ts - t_sched) * 1_000_000.0))
                        with lock:
                            metrics["splice_daemon_us"].append(d_us)
                            metrics["splice_open_us"].append(open_us)
                            total_ok[0] += 1
                        inc_sched("read_after_write")
                        write_queue.put((card, done_ts + delay_s))
                    else:
                        code = resp.get("error", {}).get("code", "err")
                        record_err("splice", str(code))
                except Exception as exc:
                    record_err("splice", type(exc).__name__)
        finally:
            conn.close()

    def read_after_write_worker() -> None:
        conn = V3Conn(sock_path, ws, timeout=90.0)
        try:
            while not (stop_event.is_set() and write_queue.empty() and put_queue.empty()):
                try:
                    card, t_sched = write_queue.get(timeout=0.2)
                except queue.Empty:
                    continue
                if time.monotonic() > stop_at + 20.0:
                    continue
                wait_s = t_sched - time.monotonic()
                if wait_s > 0:
                    time.sleep(wait_s)
                inc_sent("read_after_write")
                try:
                    resp, wall_us = conn.call({"op": "read", "path": card})
                    done_ts = time.monotonic()
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        open_us = max(d_us, int((done_ts - t_sched) * 1_000_000.0))
                        with lock:
                            metrics["read_after_write_daemon_us"].append(d_us)
                            metrics["read_after_write_open_us"].append(open_us)
                            total_ok[0] += 1
                    else:
                        code = resp.get("error", {}).get("code", "err")
                        record_err("read_after_write", str(code))
                except Exception as exc:
                    record_err("read_after_write", type(exc).__name__)
        finally:
            conn.close()

    def steady_read_worker(worker_idx: int, n_workers: int) -> None:
        interval = n_workers / steady_read_rps
        conn = V3Conn(sock_path, ws, timeout=60.0)
        try:
            i = worker_idx
            while time.monotonic() < stop_at:
                t_loop = time.monotonic()
                card = steady_cards[i % len(steady_cards)]
                i += n_workers
                inc_sent("steady_read")
                try:
                    resp, wall_us = conn.call({"op": "read", "path": card})
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        record("steady_read_daemon_us", d_us)
                    else:
                        record_err("steady_read", str(resp.get("error", {}).get("code", "err")))
                except Exception as exc:
                    record_err("steady_read", type(exc).__name__)
                rem = interval - (time.monotonic() - t_loop)
                if rem > 0 and time.monotonic() < stop_at:
                    time.sleep(rem)
        finally:
            conn.close()

    def check_write_worker() -> None:
        conn = V3Conn(sock_path, ws, timeout=90.0)
        try:
            while not (stop_event.is_set() and cw_queue.empty()):
                try:
                    card, t_sched = cw_queue.get(timeout=0.2)
                except queue.Empty:
                    continue
                if time.monotonic() > stop_at + 20.0:
                    continue
                inc_sent("check_write")
                try:
                    resp, wall_us = conn.call(make_check_write_req(ws, card))
                    done_ts = time.monotonic()
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        open_us = max(d_us, int((done_ts - t_sched) * 1_000_000.0))
                        with lock:
                            metrics["check_write_daemon_us"].append(d_us)
                            metrics["check_write_open_us"].append(open_us)
                            total_ok[0] += 1
                    else:
                        record_err("check_write", str(resp.get("error", {}).get("code", "err")))
                except Exception as exc:
                    record_err("check_write", type(exc).__name__)
        finally:
            conn.close()

    def walk_worker(worker_idx: int, n_workers: int) -> None:
        interval = n_workers / walk_rps
        conn = V3Conn(sock_path, ws, timeout=90.0)
        try:
            i = worker_idx
            while time.monotonic() < stop_at:
                t_loop = time.monotonic()
                card = bench_cards[i % len(bench_cards)]
                i += n_workers
                inc_sent("walk")
                try:
                    resp, wall_us = conn.call(
                        {"op": "walk", "path": card, "down": False, "depth": 1}
                    )
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        record("walk_daemon_us", d_us)
                    else:
                        record_err("walk", str(resp.get("error", {}).get("code", "err")))
                except Exception as exc:
                    record_err("walk", type(exc).__name__)
                rem = interval - (time.monotonic() - t_loop)
                if rem > 0 and time.monotonic() < stop_at:
                    time.sleep(rem)
        finally:
            conn.close()

    def mounts_worker(worker_idx: int, n_workers: int) -> None:
        interval = n_workers / mounts_rps
        conn = V3Conn(sock_path, ws, timeout=30.0)
        try:
            while time.monotonic() < stop_at:
                t_loop = time.monotonic()
                inc_sent("mounts")
                try:
                    resp, wall_us = conn.call({"op": "mounts"})
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        record("mounts_daemon_us", d_us)
                    else:
                        record_err("mounts", str(resp.get("error", {}).get("code", "err")))
                except Exception as exc:
                    record_err("mounts", type(exc).__name__)
                rem = interval - (time.monotonic() - t_loop)
                if rem > 0 and time.monotonic() < stop_at:
                    time.sleep(rem)
        finally:
            conn.close()

    sql_queries = [
        (
            "SELECT path, status, owner FROM record WHERE type = 'task' "
            "AND path LIKE 'year=2026/month=12/25-04-mrd-engine-perf/tasks/%' "
            "ORDER BY status, path"
        ),
        "SELECT count(*) FROM record",
    ]

    def sql_worker(worker_idx: int, n_workers: int, use_snapshot: bool = False) -> None:
        interval = n_workers / sql_rps
        conn = V3Conn(sock_path, ws, timeout=90.0)
        kind = "sql_snapshot" if use_snapshot else "sql"
        metric_key = "sql_snapshot_daemon_us" if use_snapshot else "sql_daemon_us"
        try:
            i = worker_idx
            while time.monotonic() < stop_at:
                t_loop = time.monotonic()
                q = sql_queries[i % len(sql_queries)]
                i += 1
                inc_sent(kind)
                req: dict[str, object] = {"op": "sql", "query": q}
                if use_snapshot:
                    req["snapshot"] = True
                try:
                    resp, wall_us = conn.call(req)
                    if resp.get("ok"):
                        d_us = int(resp.get("meta", {}).get("duration_us", int(wall_us)))
                        record(metric_key, d_us)
                        if use_snapshot:
                            st = str(resp.get("body", {}).get("state", "unknown"))
                            with lock:
                                sql_snapshot_states[st] += 1
                    else:
                        record_err(kind, str(resp.get("error", {}).get("code", "err")))
                except Exception as exc:
                    record_err(kind, type(exc).__name__)
                rem = interval - (time.monotonic() - t_loop)
                if rem > 0 and time.monotonic() < stop_at:
                    time.sleep(rem)
        finally:
            conn.close()

    def ext_touch_worker() -> None:
        p = ws / ext_touch_rel
        tick = 0
        while time.monotonic() < stop_at:
            tick += 1
            try:
                p.write_text(
                    f"---\ntype: agent\ntags: [type/agent]\n---\n## Notes\n\next-{tick}\n"
                )
            except OSError:
                pass
            time.sleep(2.0)

    threads: list[threading.Thread] = []
    # Open-loop worker pools sized so stalls do not throttle scheduled arrivals.
    n_puts = 16
    n_raw = 32
    n_cw = 32
    n_steady = 4
    n_walk = 4
    n_mounts = 2

    sched_threads = [
        threading.Thread(target=open_loop_scheduler, args=("splice", put_rps, put_queue), daemon=True),
        threading.Thread(target=open_loop_scheduler, args=("check_write", check_write_rps, cw_queue), daemon=True),
    ]
    for _ in range(n_puts):
        threads.append(threading.Thread(target=put_worker, daemon=True))
    for _ in range(n_raw):
        threads.append(threading.Thread(target=read_after_write_worker, daemon=True))
    for _ in range(n_cw):
        threads.append(threading.Thread(target=check_write_worker, daemon=True))
    for i in range(n_steady):
        threads.append(threading.Thread(target=steady_read_worker, args=(i, n_steady), daemon=True))
    for i in range(n_walk):
        threads.append(threading.Thread(target=walk_worker, args=(i, n_walk), daemon=True))
    for i in range(n_mounts):
        threads.append(threading.Thread(target=mounts_worker, args=(i, n_mounts), daemon=True))
    if not step1_only:
        for i in range(sql_conns):
            threads.append(threading.Thread(target=sql_worker, args=(i, sql_conns, False), daemon=True))
        if supports_sql_snapshot:
            snap_conns = max(2, sql_conns // 2)
            for i in range(snap_conns):
                threads.append(threading.Thread(target=sql_worker, args=(i, snap_conns, True), daemon=True))
    threads.append(threading.Thread(target=ext_touch_worker, daemon=True))

    t_start = time.monotonic()
    for t in threads:
        t.start()
    for t in sched_threads:
        t.start()

    for t in sched_threads:
        t.join(timeout=duration_s + 10.0)
    stop_event.set()
    for t in threads:
        t.join(timeout=100.0)
    elapsed_s = time.monotonic() - t_start

    # Compute closed-loop scheduled counts from target rates over duration_s.
    scheduled_counts["steady_read"] = int(round(steady_read_rps * duration_s))
    scheduled_counts["walk"] = int(round(walk_rps * duration_s))
    scheduled_counts["mounts"] = int(round(mounts_rps * duration_s))
    if not step1_only:
        scheduled_counts["sql"] = int(round(sql_rps * duration_s))
        if supports_sql_snapshot:
            scheduled_counts["sql_snapshot"] = int(round(sql_rps * duration_s))

    unsent_counts = {
        k: max(0, scheduled_counts[k] - sent_counts[k]) for k in scheduled_counts
    }
    load_snap = host_load_snapshot(cpu_before)
    daemon_cpu_after = proc_cpu_seconds(daemon_pid)
    daemon_cpu_s: float | None = None
    daemon_core_pct: float | None = None
    if daemon_cpu_before is not None and daemon_cpu_after is not None:
        daemon_cpu_s = round(max(0.0, daemon_cpu_after - daemon_cpu_before), 2)
        daemon_core_pct = round(100.0 * daemon_cpu_s / max(elapsed_s, 0.1), 1)
    log_stats = parse_daemon_log_slice(log_path, log_offset)
    timing_stats = parse_timing_log_slice(timing_path, timing_offset)
    return {
        "load_model": "open-loop (puts, read_after_write, check_write) + closed-loop (steady_read, walk, mounts, sql)",
        "duration_s": round(elapsed_s, 1),
        "window_s": round(duration_s, 1),
        "daemon_cpu_s": daemon_cpu_s,
        "daemon_core_pct": daemon_core_pct,
        "total_ok": total_ok[0],
        "achieved_rps": round(total_ok[0] / max(elapsed_s, 0.1), 1),
        "scheduled_counts": dict(scheduled_counts),
        "sent_counts": dict(sent_counts),
        "unsent_counts": unsent_counts,
        "errors": dict(errors),
        "sql_lock_timeouts": sql_lock_timeouts[0],
        "sql_snapshot_lock_timeouts": sql_snapshot_lock_timeouts[0],
        "sql_snapshot_states": dict(sql_snapshot_states),
        "supports_sql_snapshot": supports_sql_snapshot,
        "splice_workspace_busy": splice_workspace_busy[0],
        "busy_holders": dict(busy_holders),
        "busy_holder_held_s": busy_holder_held_s,
        "put_busy_hold_s": put_busy_hold_s,
        "put_hold_outcomes": dict(put_hold_outcomes),
        "put_hold_waited_us": put_hold_waited_us,
        "put_hold_attempts": put_hold_attempts,
        "put_workers": n_puts,
        "host_load": load_snap,
        "metrics_us": metrics,
        "log": log_stats,
        "timing": timing_stats,
    }


def wait_until_warm(
    conn: V3Conn,
    card_rel: str,
    timeout_s: float = 1200.0,
    log_path: Path | None = None,
    allow_no_watcher: bool = True,
) -> float:
    """Poll `walk` until the cold-start `corpus_warming` gate clears."""
    t0 = time.monotonic()
    deadline = t0 + timeout_s
    attempts = 0
    last_resp: dict | None = None
    while time.monotonic() < deadline:
        attempts += 1
        resp, _ = conn.call({"op": "walk", "path": card_rel, "down": False, "depth": 1})
        if resp.get("ok"):
            return time.monotonic() - t0
        last_resp = resp
        code = resp.get("error", {}).get("code")
        if code in ("corpus_warming", "workspace_busy"):
            if not allow_no_watcher and log_path is not None and attempts % 3 == 0:
                try:
                    txt = log_path.read_text(errors="replace")
                    if "kernel watcher start failed" in txt:
                        bad = [ln for ln in txt.splitlines() if "kernel watcher start failed" in ln]
                        raise RuntimeError(
                            f"kernel watcher failed during cold warm-up: {bad[0]} "
                            "(pass --allow-no-watcher to override)"
                        )
                except OSError:
                    pass
            if attempts == 1 or attempts % 5 == 0:
                log(f"  still warming ({code}, elapsed={time.monotonic() - t0:.1f}s)...")
            time.sleep(1.0)
            continue
        raise RuntimeError(f"cold warm walk failed: {resp}")
    raise RuntimeError(f"cold warm walk timed out after {timeout_s:.0f}s; last={last_resp}")


def collect_verification_snapshot(
    sock_path: Path,
    ws: Path,
    read_paths: list[str],
    sql_queries: list[tuple[str, str]],
) -> dict[str, object]:
    """Read named documents and run SQL queries for post-load content equality."""
    conn = V3Conn(sock_path, ws, timeout=300.0)
    try:
        reads: dict[str, dict[str, object]] = {}
        for rel in read_paths:
            resp, _ = conn.call({"op": "read", "path": rel})
            if not resp.get("ok"):
                reads[rel] = {"error": resp.get("error")}
                continue
            body = resp.get("body", {})
            # Compare content-bearing fields (file_rev, words_total, props/frontmatter, toc, anchors).
            reads[rel] = {
                "file_rev": body.get("file_rev"),
                "words_total": body.get("words_total"),
                "props": body.get("props") or body.get("frontmatter"),
                "toc": body.get("toc"),
                "anchors": body.get("anchors"),
            }
            # Also verify Notes section bytes via sections read on bench cards.
            if rel.startswith(BENCH_DIR_REL + "/"):
                s_resp, _ = conn.call(
                    {"op": "read", "path": rel, "sections": [{"hpath": [{"h": "Notes"}]}]}
                )
                if s_resp.get("ok"):
                    reads[rel]["notes_sections"] = s_resp.get("body", {}).get("sections")
                else:
                    reads[rel]["notes_sections_error"] = s_resp.get("error")

        sql_results: dict[str, dict[str, object]] = {}
        for name, query in sql_queries:
            # Issue a second call if the first returned stale snapshot (after writers stopped,
            # a second call observes the committed head so both daemons answer the same tree).
            chosen: dict | None = None
            for _ in range(3):
                resp, _ = conn.call({"op": "sql", "query": query})
                chosen = resp
                if resp.get("ok") and resp.get("body", {}).get("state") != "STALE":
                    break
                time.sleep(0.3)
            assert chosen is not None
            if not chosen.get("ok"):
                sql_results[name] = {"error": chosen.get("error")}
            else:
                body = chosen.get("body", {})
                sql_results[name] = {
                    "row_count": body.get("row_count"),
                    "rows": body.get("rows"),
                    "state": body.get("state"),
                    "as_of_fingerprint": body.get("as_of_fingerprint"),
                    "error": body.get("error"),
                }
        return {"reads": reads, "sql": sql_results}
    finally:
        conn.close()


def verify_content_equality(
    loaded_proc: subprocess.Popen,
    loaded_sock: Path,
    mrd_cmd: list[str],
    run_dir: Path,
    ws: Path,
    bench_cards: list[str],
    steady_cards: list[str],
    ext_touch: str,
    residency_host_bytes: str,
    step1_only: bool,
) -> dict[str, object]:
    """Compare loaded daemon's answers against a fresh scratch-rebuilt daemon."""
    read_paths = list(bench_cards) + [ext_touch] + list(steady_cards[:8])
    sql_queries: list[tuple[str, str]] = []
    if not step1_only:
        sql_queries = [
            ("record_count", "SELECT count(*) FROM record"),
            (
                "session_board",
                "SELECT path, status, owner FROM record WHERE type = 'task' "
                "AND path LIKE 'year=2026/month=12/25-04-mrd-engine-perf/tasks/%' "
                "ORDER BY status, path",
            ),
            (
                "bench_seq_fm",
                "SELECT path, value FROM frontmatter WHERE key = 'bench_seq' ORDER BY path",
            ),
        ]

    log(
        f"Phase C: content equality check ({len(read_paths)} reads, "
        f"{len(sql_queries)} sql queries) against a fresh scratch daemon..."
    )
    # Give inotify a beat after writers stopped so ext-touch settles.
    time.sleep(0.5)
    loaded_snap = collect_verification_snapshot(loaded_sock, ws, read_paths, sql_queries)
    stop_daemon(loaded_proc)

    fresh_dir = run_dir / "fresh"
    fresh_dir.mkdir(parents=True, exist_ok=True)
    fresh_rt = fresh_dir / "rt"
    short_fresh_rt = False
    if len(str(fresh_rt)) > 60:
        fresh_rt = Path(f"/tmp/wbf-{os.getpid()}-{secrets.token_hex(3)}")
        short_fresh_rt = True

    fresh_proc: subprocess.Popen | None = None
    try:
        fresh_proc, fresh_sock, _, _ = start_daemon(
            mrd_cmd=mrd_cmd,
            run_dir=fresh_dir,
            runtime_dir=fresh_rt,
            ws=ws,
            residency_host_bytes=residency_host_bytes,
            enable_timing=False,
        )
        warm_fresh = V3Conn(fresh_sock, ws, timeout=300.0)
        wait_until_warm(warm_fresh, bench_cards[0], timeout_s=600.0)
        warm_fresh.close()
        fresh_snap = collect_verification_snapshot(fresh_sock, ws, read_paths, sql_queries)
    finally:
        stop_daemon(fresh_proc)
        if short_fresh_rt:
            shutil.rmtree(fresh_rt, ignore_errors=True)

    read_diffs: list[str] = []
    for rel in read_paths:
        a = loaded_snap["reads"][rel]
        b = fresh_snap["reads"][rel]
        if a != b:
            read_diffs.append(
                f"read {rel}: loaded(file_rev={a.get('file_rev')}, props={a.get('props')}) "
                f"!= fresh(file_rev={b.get('file_rev')}, props={b.get('props')})"
            )

    sql_diffs: list[str] = []
    for name, _ in sql_queries:
        a = loaded_snap["sql"][name]
        b = fresh_snap["sql"][name]
        if a.get("rows") != b.get("rows") or a.get("error") != b.get("error"):
            sql_diffs.append(
                f"sql {name}: loaded(rows={a.get('row_count')}, state={a.get('state')}, err={a.get('error')}) "
                f"!= fresh(rows={b.get('row_count')}, state={b.get('state')}, err={b.get('error')})"
            )

    passed = (len(read_diffs) == 0) and (len(sql_diffs) == 0)
    log(
        f"Phase C verdict: {'PASS' if passed else 'FAIL'} "
        f"(reads {len(read_paths) - len(read_diffs)}/{len(read_paths)}, "
        f"sql {len(sql_queries) - len(sql_diffs)}/{len(sql_queries)})"
    )
    return {
        "verdict": "PASS" if passed else "FAIL",
        "reads_checked": len(read_paths),
        "reads_matched": len(read_paths) - len(read_diffs),
        "sql_checked": len(sql_queries),
        "sql_matched": len(sql_queries) - len(sql_diffs),
        "read_diffs": read_diffs[:10],
        "sql_diffs": sql_diffs[:10],
    }


def render_markdown(report: dict[str, object]) -> str:
    meta = report["meta"]
    watcher = report["watcher"]
    pa = report["phase_a"]
    pa2 = report.get("phase_a2")
    pb = report["phase_b"]
    pc = report.get("phase_c")
    log_a = pa["log"]
    log_b = pb["log"]
    tim_b = pb["timing"]

    raw_ms = stats_ms(pb["metrics_us"]["read_after_write_daemon_us"])
    raw_open_ms = stats_ms(pb["metrics_us"].get("read_after_write_open_us", []))
    cw_ms = stats_ms(pb["metrics_us"]["check_write_daemon_us"])
    cw_open_ms = stats_ms(pb["metrics_us"].get("check_write_open_us", []))
    steady_ms = stats_ms(pb["metrics_us"]["steady_read_daemon_us"])
    splice_ms = stats_ms(pb["metrics_us"]["splice_daemon_us"])
    splice_open_ms = stats_ms(pb["metrics_us"].get("splice_open_us", []))
    walk_b_ms = stats_ms(pb["metrics_us"]["walk_daemon_us"])
    sql_ms = stats_ms(pb["metrics_us"]["sql_daemon_us"])
    sql_snap_ms = stats_ms(pb["metrics_us"].get("sql_snapshot_daemon_us", []))
    wb_a_walk_ms = stats_ms(pa["walk_after_1edit_daemon_us"])
    unsent = pb.get("unsent_counts", {})
    sent = pb.get("sent_counts", {})
    sched = pb.get("scheduled_counts", {})
    dur_b = max(float(pb["duration_s"]), 0.1)

    def rate_note(kind: str) -> str:
        if kind not in sched:
            return ""
        s_cnt = int(sent.get(kind, 0))
        u_cnt = int(unsent.get(kind, 0))
        return f" [{s_cnt/dur_b:.1f}/s sent, {u_cnt} unsent]"

    wb_phase_us = list(log_a["phase_samples_us"].get("warm.build", [])) + list(
        log_b["phase_samples_us"].get("warm.build", [])
    )
    wr_phase_us = list(log_a["phase_samples_us"].get("warm.release", [])) + list(
        log_b["phase_samples_us"].get("warm.release", [])
    )
    wfw_phase_us = list(log_b["phase_samples_us"].get("warm.flight.wait", []))
    memo_wait_us = list(log_b["phase_samples_us"].get("memo.wait", []))
    sql_timeout_count = int(log_b["phase_counts"].get("sql.store.wait.timeout", 0))
    sql_wait_us = list(log_b["phase_samples_us"].get("sql.store.wait", []))
    sql_sync_us = list(log_b["phase_samples_us"].get("sql.sync", []))

    def fmt_cell(st: dict) -> str:
        if not st["n"]:
            return "n/a (n=0)"
        return f"p50={st['p50_ms']:.1f} ms · **p95={st['p95_ms']:.1f} ms** · max={st['max_ms']:.1f} ms (n={st['n']})"

    if wb_phase_us:
        wb_phase_note = f"; slow-op `warm.build` {fmt_ms(wb_phase_us)}"
    else:
        wb_phase_note = "; 0 slow-op `warm.build` lines (>5 s)"

    if memo_wait_us:
        memo_cell = (
            f"**max={max(memo_wait_us)/1000.0:.1f} ms** · "
            f"p95={pctl([v/1000.0 for v in memo_wait_us], 0.95):.1f} ms "
            f"(n={len(memo_wait_us)} slow ops)"
        )
    else:
        memo_cell = "0 ms (0 slow ops >5 s)"

    if meta["step1_only"]:
        sql_timeout_cell = "skipped (`--step1-only`)"
        sql_snap_cell = "skipped (`--step1-only`)"
    else:
        sql_timeout_cell = (
            f"**{sql_timeout_count}** log lines (`lock_timeout` RPCs={pb['sql_lock_timeouts']}; "
            f"sql {fmt_cell(sql_ms)})"
        )
        if pb.get("supports_sql_snapshot"):
            snap_states = ", ".join(
                f"{k}={v}" for k, v in sorted(pb.get("sql_snapshot_states", {}).items())
            ) or "none"
            sql_snap_cell = (
                f"`lock_timeout` RPCs={pb.get('sql_snapshot_lock_timeouts', 0)}; "
                f"{fmt_cell(sql_snap_ms)} (states: {snap_states})"
            )
        else:
            sql_snap_cell = "unsupported on this build (`snapshot:true` not accepted)"

    by_op_str = ", ".join(f"{k}={v}" for k, v in sorted(log_b["slow_op_by_op"].items())) or "none"
    slow_cell = (
        f"**{log_b['slow_op_count']}** in {pb['duration_s']}s "
        f"(last {log_b['last_20_lines']} lines: {log_b['last_20_slow']}/{log_b['last_20_lines']}; "
        f"by op: {by_op_str})"
    )

    cf_by_trig = (
        ", ".join(f"{k}={v}" for k, v in sorted(tim_b["currency_floor_by_trigger"].items()))
        or "none"
    )
    cf_cell = (
        f"**{tim_b['currency_floor_total']}** (by trigger: {cf_by_trig}; "
        f"`currency.vouched`={tim_b['currency_vouched']}; "
        f"`door.floor.*`={tim_b['door_floor_total']})"
    )

    if pc is None:
        eq_cell = "skipped (`--skip-verify`)"
    else:
        eq_cell = (
            f"**{pc['verdict']}** "
            f"(reads {pc['reads_matched']}/{pc['reads_checked']}, "
            f"sql {pc['sql_matched']}/{pc['sql_checked']})"
        )

    watcher_line = (
        f"{'UP' if watcher['watcher_up'] else 'DOWN (WARNING)'} — "
        f"**{watcher['inotify_watches']:,}** watches across {watcher['inotify_fds']} inotify fd(s) "
        f"(host `max_user_watches={watcher['max_user_watches']}`)"
    )
    if watcher["watcher_errors"]:
        watcher_line += f" — errors: `{watcher['watcher_errors'][0]}`"

    load_a_str = fmt_host_load(pa["host_load"])
    load_b_str = fmt_host_load(pb["host_load"])

    splice_busy = int(
        pb.get("splice_workspace_busy", pb.get("errors", {}).get("splice:workspace_busy", 0))
    )
    splice_total = len(pb["metrics_us"]["splice_daemon_us"]) + sum(
        v for k, v in pb.get("errors", {}).items() if k.startswith("splice:")
    )

    if pa2 is None:
        settle_cell = "skipped"
    else:
        a2_splice = stats_ms(pa2["splice_daemon_us"])
        a2_log = pa2["log"]
        a2_wh = a2_log["phase_samples_us"].get("write.head", [])
        a2_mw = a2_log["phase_samples_us"].get("memo.wait", [])
        if a2_wh or a2_mw:
            phase_note = f"; slow-op `write.head` {fmt_ms(a2_wh)}, `memo.wait` {fmt_ms(a2_mw)}"
        else:
            phase_note = (
                "; 0 slow ops (>5 s — `SLOW_OP_LOG=5s` is const and `write.head`/`memo.wait` are "
                "ledger-only `timing::op::phase`, so <5 s puts print no phase lines without an engine threshold env)"
            )
        settle_cell = (
            f"splice {fmt_cell(a2_splice)}"
            + (f" (workspace_busy={pa2['splice_workspace_busy']})" if pa2["splice_workspace_busy"] else "")
            + phase_note
        )

    d_cpu_s = pb.get("daemon_cpu_s")
    d_core_pct = pb.get("daemon_core_pct")
    if d_cpu_s is not None and d_core_pct is not None:
        cpu_cell = f"**{d_cpu_s:.2f} CPU-s** in {pb['duration_s']}s (**{d_core_pct:.1f}%** of 1 core)"
    else:
        cpu_cell = "n/a"

    corpus_size_str = (
        f"{meta['corpus_md_files']:,} in-domain records"
        if meta.get("corpus_md_files")
        else "sessions corpus copy"
    )
    lines = [
        f"## `warm-bench` @ `{meta['sha']}` ({meta['timestamp_utc']})",
        "",
        f"- **Host:** `{meta['host']}` (`nproc={meta['nproc']}`)",
        f"- **Host load:** Phase A: `{load_a_str}` · Phase B: `{load_b_str}`",
        f"- **Daemon CPU (Phase B):** {cpu_cell}",
        f"- **Kernel watcher:** {watcher_line}",
        f"- **Binary:** `{meta['mrd_version']}` (`MRD_RESIDENCY_HOST_BYTES={meta['residency_host_bytes']}`)",
        f"- **Corpus:** {corpus_size_str} (isolated copy of `{meta['corpus_origin']}`, copied in {meta['copy_s']}s)",
        f"- **Cold warm-up:** initial walk={meta['cold_walk_s']:.1f}s"
        + ("" if meta["step1_only"] else f", initial sql={meta['cold_sql_s']:.1f}s")
        + f"; daemon RSS after warm={meta['rss_after_warm_mib']} MiB, peak HWM={meta['hwm_end_mib']} MiB",
        f"- **Load model:** {pb.get('load_model', 'closed-loop')}",
        f"- **Load achieved (Phase B):** {pb['total_ok']} ok ops in {pb['duration_s']}s ({pb['achieved_rps']} req/s; target {meta['target_rps']} req/s; unsent={unsent or 'none'}; errors={pb['errors'] or 'none'})",
        f"- **Command:** `{meta['command']}`",
        "",
        "| Acceptance row | Desk before | Target | Measured @ `{}` | Host load |".format(meta["sha"]),
        "|---|---|---|---|---|",
        f"| Read of card written {meta['read_after_write_ms']} ms earlier under fleet puts (open-loop / daemon p95) | 6–21 s | < 50 ms | open-loop {fmt_cell(raw_open_ms)}; daemon {fmt_cell(raw_ms)}{rate_note('read_after_write')} | {load_b_str} |",
        f"| `warm.build` after 1-file edit | 3.8–6.7 s | < 50 ms | walk {fmt_cell(wb_a_walk_ms)}{wb_phase_note} | {load_a_str} |",
        f"| `sql.store.wait.timeout` lines (concurrent sql under writes, default) | present | 0 | {sql_timeout_cell}{rate_note('sql')} | {load_b_str} |",
        f"| `sql` with `snapshot:true` under ongoing writes/sync | — | < 50 ms / 0 timeouts | {sql_snap_cell}{rate_note('sql_snapshot')} | {load_b_str} |",
        f"| `memo.wait` max | 11.5 s | < 100 ms | {memo_cell} | {load_b_str} |",
        f"| `slow op` lines over 5 s | 12–20 of 20 | 0 | {slow_cell} | {load_b_str} |",
        f"| `check_write` under ongoing puts (open-loop / daemon p95) | 51–105 s queue (older) | < 50 ms | open-loop {fmt_cell(cw_open_ms)}; daemon {fmt_cell(cw_ms)}{rate_note('check_write')} | {load_b_str} |",
        f"| Puts refused with `workspace_busy` under load | — | 0 | **{splice_busy}** / {splice_total} puts (open-loop {fmt_cell(splice_open_ms)}){rate_note('splice')} | {load_b_str} |",
        f"| External edit before put (`ring.rs` settle / `write.head` / `memo.wait`) | — | < 100 ms | {settle_cell} | {load_a_str} |",
        f"| Currency floor sweeps (`currency.floor.*`) | — | 0 | {cf_cell} | {load_b_str} |",
        f"| Daemon CPU over load phase (`utime+stime`) | — | — | {cpu_cell} | {load_b_str} |",
        f"| Post-load content equality (vs fresh scratch daemon) | — | PASS | {eq_cell} | — |",
        "",
        "### Supporting phases & controls (Phase B)",
        "",
        f"- Untouched named `read` (control): {fmt_cell(steady_ms)}",
        f"- `splice` (puts): {fmt_cell(splice_ms)}",
        f"- `walk` (under load): {fmt_cell(walk_b_ms)}",
        f"- `warm.flight.wait` (slow ops): {fmt_ms(wfw_phase_us)}",
        f"- `warm.release` (slow ops): {fmt_ms(wr_phase_us)}",
        f"- `sql.store.wait` (slow ops): {fmt_ms(sql_wait_us)}; `sql.sync`: {fmt_ms(sql_sync_us)}",
    ]
    lines.extend(render_lock_section(pb))
    if pc and (pc["read_diffs"] or pc["sql_diffs"]):
        lines.extend(["", "### Content equality diffs (first 10)", "", "```text"])
        lines.extend(pc["read_diffs"])
        lines.extend(pc["sql_diffs"])
        lines.append("```")
    if log_b["sample_slow_lines"]:
        lines.extend(["", "### Sample `slow op` lines (first 5)", "", "```text"])
        lines.extend(log_b["sample_slow_lines"])
        lines.append("```")
    return "\n".join(lines) + "\n"


def parse_args(argv: list[str]) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Bench real mrd registry daemon on a copy of home-wiki-sessions."
    )
    ap.add_argument("--mrd", type=Path, default=None, help="Prebuilt mrd binary path")
    ap.add_argument("--skip-build", action="store_true", help="Reuse target/release/mrd without cargo build")
    ap.add_argument("--corpus", type=Path, default=None, help="Existing clean copy of home-wiki-sessions")
    ap.add_argument("--repo-url", default=DEFAULT_REPO_URL, help="Git URL for sessions corpus shallow clone")
    ap.add_argument(
        "--cache-dir",
        type=Path,
        default=Path.home() / ".cache" / "mrd-warm-bench",
        help="Host cache dir for reusable shallow clone",
    )
    ap.add_argument("--refresh-corpus", action="store_true", help="Re-clone cached shallow copy")
    ap.add_argument(
        "--reuse-copy",
        action="store_true",
        help="Run directly in the cached sessions-shallow bench copy (0s copy; cleans agents/warm-bench and .meridian before/after; single-runner only)",
    )
    ap.add_argument(
        "--shared-xdg",
        action="store_true",
        help="Reuse <cache-dir>/xdg-shared for checkpoint-v2 and sql.duckdb across SHAs (cleans parsed-v1 and registry backing per run; single-runner only)",
    )
    ap.add_argument("--duration", type=float, default=45.0, help="Fleet load duration in seconds (default: 45)")
    ap.add_argument("--warm-iters", type=int, default=5, help="Phase A 1-file-edit iterations (default: 5)")
    ap.add_argument("--rate", type=float, default=44.0, help="Target total req/s in Phase B (default: 44)")
    ap.add_argument("--sql-conns", type=int, default=8, help="Concurrent sql connections in Phase B (default: 8)")
    ap.add_argument("--read-after-write-ms", type=int, default=100, help="Delay before reading just-written card")
    ap.add_argument(
        "--residency-host-bytes",
        default=str(DEFAULT_RESIDENCY_HOST_BYTES),
        help="MRD_RESIDENCY_HOST_BYTES value (default: 40 GiB, '0' for eager, 'auto' for daemon default)",
    )
    ap.add_argument("--step1-only", action="store_true", help="Skip SQL warm-up and concurrent SQL load")
    ap.add_argument("--skip-verify", action="store_true", help="Skip Phase C fresh-daemon content equality check")
    ap.add_argument(
        "--allow-no-watcher",
        action="store_true",
        help="Continue even if the kernel inotify watcher failed to start (default: fail fast)",
    )
    ap.add_argument("--json", type=Path, default=None, help="Write JSON report to path")
    ap.add_argument("--markdown", type=Path, default=None, help="Write Markdown report to path")
    ap.add_argument("--keep-tmp", action="store_true", help="Keep temporary bench dir on exit")
    ap.add_argument(
        "--put-busy-hold",
        type=float,
        default=0.0,
        help="Send each Phase B put the way a seat does since ccc-statusd PR 2500: "
        "resend on workspace_busy within this many seconds (14 is the seat's budget; 0 = no retry)",
    )
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    root = repo_root()
    sha = git_head_sha(root)

    if args.mrd is not None:
        mrd_bin = args.mrd.resolve()
        if not os.access(mrd_bin, os.X_OK):
            raise RuntimeError(f"--mrd is not executable: {mrd_bin}")
    elif args.skip_build:
        mrd_bin = (root / "target" / "release" / "mrd").resolve()
        if not os.access(mrd_bin, os.X_OK):
            raise RuntimeError(f"--skip-build set but {mrd_bin} is missing")
    else:
        mrd_bin = build_mrd(root)

    mrd_cmd, mrd_version = resolve_mrd_cmd(mrd_bin)
    m_sha = re.search(r"\bgit\s+([0-9a-f]{8,40})\b", mrd_version)
    if m_sha:
        sha = m_sha.group(1)[:8]
    log(f"using {mrd_bin} ({mrd_version})")

    runs_parent = args.cache_dir / "runs"
    runs_parent.mkdir(parents=True, exist_ok=True)
    run_dir = Path(tempfile.mkdtemp(prefix="warm-bench-", dir=str(runs_parent)))
    runtime_dir = run_dir / "rt"
    short_rt_created = False
    if len(str(runtime_dir)) > 60:
        runtime_dir = Path(f"/tmp/wb-{os.getpid()}-{secrets.token_hex(3)}")
        short_rt_created = True

    proc: subprocess.Popen | None = None
    active_ws: Path | None = None
    try:
        ws = run_dir / "ws"
        corpus_info = prepare_corpus_copy(
            source_corpus=args.corpus,
            repo_url=args.repo_url,
            cache_dir=args.cache_dir,
            work_ws=ws,
            refresh=args.refresh_corpus,
            reuse_copy=args.reuse_copy,
        )
        ws = corpus_info["ws"]  # type: ignore[assignment]
        active_ws = ws

        xdg_override = (args.cache_dir / "xdg-shared") if args.shared_xdg else None
        proc, sock_path, log_path, timing_path = start_daemon(
            mrd_cmd=mrd_cmd,
            run_dir=run_dir,
            runtime_dir=runtime_dir,
            ws=ws,
            residency_host_bytes=args.residency_host_bytes,
            enable_timing=True,
            xdg_override=xdg_override,
        )

        bench_cards: list[str] = corpus_info["bench_cards"]  # type: ignore[assignment]
        steady_cards: list[str] = corpus_info["steady_cards"]  # type: ignore[assignment]
        ext_touch: str = corpus_info["ext_touch"]  # type: ignore[assignment]

        log("cold warm-up: building initial warm generation...")
        warm_conn = V3Conn(sock_path, ws, timeout=1200.0)
        cold_walk_s = wait_until_warm(
            warm_conn,
            bench_cards[0],
            timeout_s=1200.0,
            log_path=log_path,
            allow_no_watcher=args.allow_no_watcher,
        )
        log(f"initial warm generation ready in {cold_walk_s:.1f}s")

        # Inspect kernel watcher right after initial warm-up (when watches are armed).
        watcher = inspect_watcher(proc.pid, log_path)
        log(
            f"kernel watcher: up={watcher['watcher_up']} "
            f"watches={watcher['inotify_watches']} fds={watcher['inotify_fds']} "
            f"max_user_watches={watcher['max_user_watches']}"
        )
        if not watcher["watcher_up"]:
            msg = (
                f"kernel watcher NOT up (watches={watcher['inotify_watches']}, "
                f"max_user_watches={watcher['max_user_watches']}, "
                f"errors={watcher['watcher_errors']})"
            )
            if not args.allow_no_watcher:
                raise RuntimeError(
                    f"{msg} — refusing to measure a watcher-less daemon "
                    "(pass --allow-no-watcher to override)"
                )
            log(f"WARNING: {msg}")

        cold_sql_s = 0.0
        supports_sql_snapshot = False
        if not args.step1_only:
            log("cold warm-up: building initial sql.duckdb store...")
            t_cs = time.monotonic()
            s_resp, _ = warm_conn.call({"op": "sql", "query": "SELECT count(*) FROM record"})
            if not s_resp.get("ok"):
                raise RuntimeError(f"cold sql warm-up failed: {s_resp}")
            cold_sql_s = time.monotonic() - t_cs
            rows_val = s_resp.get("body", {}).get("rows")
            if isinstance(rows_val, list) and rows_val and isinstance(rows_val[0], list) and rows_val[0]:
                try:
                    corpus_info["md_files"] = int(rows_val[0][0])
                except (TypeError, ValueError):
                    pass
            log(f"initial sql.duckdb ready in {cold_sql_s:.1f}s (rows={rows_val})")
            snap_probe, _ = warm_conn.call({"op": "sql", "query": "SELECT 1", "snapshot": True})
            supports_sql_snapshot = bool(snap_probe.get("ok"))
            log(f"sql snapshot:true probe -> supported={supports_sql_snapshot}")
        warm_conn.close()

        mem_warm = proc_mem_mib(proc.pid)
        log(f"daemon memory after warm-up: {mem_warm}")

        phase_a = run_phase_a_warm_build(
            sock_path=sock_path,
            ws=ws,
            log_path=log_path,
            timing_path=timing_path,
            card_rel=bench_cards[0],
            iters=args.warm_iters,
        )

        # Prime a live `sub` watcher (as ccc-statusd holds on desks) for Phase A2 and Phase B.
        sub_watcher: SubWatcher | None = None
        try:
            sub_watcher = SubWatcher(sock_path, ws)
            phase_a2 = run_phase_a2_ext_edit_settle(
                sock_path=sock_path,
                ws=ws,
                log_path=log_path,
                card_rel=bench_cards[0],
                ext_rel=ext_touch,
                iters=min(3, max(1, args.warm_iters)),
            )

            phase_b = run_phase_b_fleet_load(
                daemon_pid=proc.pid,
                sock_path=sock_path,
                ws=ws,
                log_path=log_path,
                timing_path=timing_path,
                bench_cards=bench_cards,
                steady_cards=steady_cards,
                ext_touch_rel=ext_touch,
                duration_s=args.duration,
                target_rps=args.rate,
                sql_conns=args.sql_conns,
                read_after_write_ms=args.read_after_write_ms,
                step1_only=args.step1_only,
                supports_sql_snapshot=supports_sql_snapshot,
                put_busy_hold_s=args.put_busy_hold,
            )
        finally:
            if sub_watcher is not None:
                sub_watcher.close()

        # Re-check watcher at end in case a failure occurred during load.
        watcher_end = inspect_watcher(proc.pid, log_path)
        if watcher_end["watcher_errors"] and not watcher["watcher_errors"]:
            watcher = watcher_end
        else:
            watcher["inotify_watches_end"] = watcher_end["inotify_watches"]

        mem_end = proc_mem_mib(proc.pid)
        log(f"daemon memory at end: {mem_end}")

        phase_c = None
        if not args.skip_verify:
            try:
                phase_c = verify_content_equality(
                    loaded_proc=proc,
                    loaded_sock=sock_path,
                    mrd_cmd=mrd_cmd,
                    run_dir=run_dir,
                    ws=ws,
                    bench_cards=bench_cards,
                    steady_cards=steady_cards,
                    ext_touch=ext_touch,
                    residency_host_bytes=args.residency_host_bytes,
                    step1_only=args.step1_only,
                )
            except Exception as exc:
                log(f"Phase C error (preserving Phase A/A2/B report): {exc}")
                phase_c = {
                    "verdict": f"ERROR ({exc})",
                    "reads_checked": 0,
                    "reads_matched": 0,
                    "sql_checked": 0,
                    "sql_matched": 0,
                    "read_diffs": [],
                    "sql_diffs": [],
                }
            finally:
                proc = None  # already stopped by verify_content_equality

        cmd_str = "heavy --not 'cos-*' --mem 16 tools/warm-bench.py"
        if args.step1_only:
            cmd_str += " --step1-only"

        report = {
            "meta": {
                "sha": sha,
                "mrd_version": mrd_version,
                "host": socket.gethostname(),
                "nproc": os.cpu_count(),
                "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                "residency_host_bytes": args.residency_host_bytes,
                "corpus_origin": corpus_info["origin"],
                "corpus_md_files": corpus_info["md_files"],
                "copy_s": corpus_info["copy_s"],
                "cold_walk_s": round(cold_walk_s, 1),
                "cold_sql_s": round(cold_sql_s, 1),
                "rss_after_warm_mib": mem_warm.get("VmRSS"),
                "hwm_end_mib": mem_end.get("VmHWM"),
                "target_rps": args.rate,
                "read_after_write_ms": args.read_after_write_ms,
                "step1_only": args.step1_only,
                "command": cmd_str,
            },
            "watcher": watcher,
            "phase_a": phase_a,
            "phase_a2": phase_a2,
            "phase_b": phase_b,
            "phase_c": phase_c,
        }

        md = render_markdown(report)
        print(md, end="", flush=True)

        if args.markdown is not None:
            args.markdown.parent.mkdir(parents=True, exist_ok=True)
            args.markdown.write_text(md)
        if args.json is not None:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(report, indent=2) + "\n")

        if phase_c is not None and phase_c["verdict"] != "PASS":
            return 2
        return 0
    finally:
        stop_daemon(proc)
        if args.reuse_copy and active_ws is not None:
            for stale in (active_ws / BENCH_DIR_REL, active_ws / ".meridian"):
                if stale.exists():
                    shutil.rmtree(stale, ignore_errors=True)
        if not args.keep_tmp:
            shutil.rmtree(run_dir, ignore_errors=True)
            if short_rt_created:
                shutil.rmtree(runtime_dir, ignore_errors=True)
        else:
            log(f"--keep-tmp set; left {run_dir} (runtime {runtime_dir})")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    sys.exit(main())
