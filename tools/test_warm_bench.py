#!/usr/bin/env python3
"""Unit tests for tools/warm-bench.py log parsers and report rendering."""

import ast
import importlib.util
import tempfile
import unittest
from pathlib import Path

MOD_PATH = Path(__file__).resolve().parent / "warm-bench.py"
SPEC = importlib.util.spec_from_file_location("warm_bench", MOD_PATH)
assert SPEC is not None and SPEC.loader is not None
wb = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(wb)


class WarmBenchTest(unittest.TestCase):
    def test_parse_daemon_log_slice(self) -> None:
        sample = (
            "feed: applied 2 path(s)\n"
            "registry: pre-warmed 1 changed workspace(s)\n"
            "registry: slow op read duration_us=7420000 started_unix_ms=1798171740000 "
            "on /tmp/ws peer_pid=123 phases_us[warm.flight.wait=3200000 warm.build=4100000 "
            "memo.wait=950000x3 read.serve=42] — total time in dispatch\n"
            "registry: slow op sql duration_us=12100000 started_unix_ms=1798171745000 "
            "on /tmp/ws phases_us[sql.store.wait.timeout=8000000 memo.wait=2200000x2 "
            "sql.sync=1900000] — total time in dispatch\n"
        )
        with tempfile.NamedTemporaryFile("wb", delete=True) as f:
            f.write(sample.encode())
            f.flush()
            parsed = wb.parse_daemon_log_slice(Path(f.name), 0)

        self.assertEqual(parsed["slow_op_count"], 2)
        self.assertEqual(parsed["slow_op_by_op"], {"read": 1, "sql": 1})
        self.assertEqual(parsed["last_20_lines"], 4)
        self.assertEqual(parsed["last_20_slow"], 2)
        self.assertEqual(parsed["phase_samples_us"]["warm.build"], [4_100_000])
        self.assertEqual(parsed["phase_samples_us"]["memo.wait"], [950_000, 2_200_000])
        self.assertEqual(parsed["phase_counts"]["memo.wait"], 5)
        self.assertEqual(parsed["phase_counts"]["sql.store.wait.timeout"], 1)

    def test_parse_timing_log_slice(self) -> None:
        sample = (
            "mrd-timing cmd=daemon who=p1.t1 phase=currency.vouched us=120\n"
            "mrd-timing cmd=daemon who=p1.t2 phase=currency.floor.no_feed us=4100000\n"
            "mrd-timing cmd=daemon who=p1.t3 phase=currency.floor.cookie_unproven us=5200000\n"
            "mrd-timing cmd=daemon who=p1.t4 phase=door.vouched us=80\n"
            "mrd-timing cmd=daemon who=p1.t5 phase=door.floor.collapse us=120000\n"
            "mrd-timing: diagnostic ignored\n"
        )
        with tempfile.NamedTemporaryFile("wb", delete=True) as f:
            f.write(sample.encode())
            f.flush()
            parsed = wb.parse_timing_log_slice(Path(f.name), 0)

        self.assertEqual(parsed["currency_floor_total"], 2)
        self.assertEqual(
            parsed["currency_floor_by_trigger"],
            {"no_feed": 1, "cookie_unproven": 1},
        )
        self.assertEqual(parsed["currency_vouched"], 1)
        self.assertEqual(parsed["door_floor_total"], 1)
        self.assertEqual(parsed["door_vouched"], 1)

    def test_render_markdown_contains_all_rows(self) -> None:
        report = {
            "meta": {
                "sha": "2e70ea90",
                "mrd_version": "mrd 1.2.0 (2e70ea90)",
                "host": "rs-lax-2",
                "nproc": 16,
                "timestamp_utc": "2026-12-25T05:35:00Z",
                "residency_host_bytes": "42949672960",
                "corpus_origin": wb.DEFAULT_REPO_URL,
                "corpus_md_files": 391535,
                "copy_s": 12.3,
                "cold_walk_s": 21.0,
                "cold_sql_s": 45.0,
                "rss_after_warm_mib": 3100.0,
                "hwm_end_mib": 3600.0,
                "target_rps": 44.0,
                "read_after_write_ms": 100,
                "step1_only": False,
                "command": "heavy --not 'cos-*' --mem 16 tools/warm-bench.py",
            },
            "watcher": {
                "watcher_up": True,
                "inotify_fds": 1,
                "inotify_watches": 225100,
                "max_user_watches": 1048576,
                "max_user_instances": 1024,
                "watcher_errors": [],
            },
            "phase_a": {
                "iters": 5,
                "splice_daemon_us": [50_000],
                "walk_after_1edit_daemon_us": [4_200_000, 4_500_000],
                "host_load": {
                    "nproc": 16,
                    "load1": 8.0,
                    "load5": 7.5,
                    "load15": 7.0,
                    "load1_per_cpu": 0.5,
                    "cpu_busy_pct": 42.0,
                    "steal_pct": 0.0,
                    "mem_avail_gib": 80.0,
                },
                "log": {
                    "phase_samples_us": {"warm.build": [4_100_000], "warm.release": [900_000]},
                    "phase_counts": {"warm.build": 1},
                },
                "timing": {
                    "currency_floor_total": 0,
                    "currency_floor_by_trigger": {},
                    "currency_vouched": 5,
                    "door_floor_total": 0,
                    "door_vouched": 5,
                },
            },
            "phase_a2": {
                "iters": 3,
                "splice_daemon_us": [5_200_000],
                "concurrent_probe_daemon_us": [4_900_000],
                "splice_workspace_busy": 0,
                "log": {
                    "phase_samples_us": {
                        "write.head": [5_100_000],
                        "memo.wait": [4_800_000],
                    },
                    "phase_counts": {"write.head": 1, "memo.wait": 1},
                },
            },
            "phase_b": {
                "duration_s": 45.0,
                "daemon_cpu_s": 12.34,
                "daemon_core_pct": 27.4,
                "total_ok": 1200,
                "achieved_rps": 26.7,
                "errors": {"splice:workspace_busy": 3},
                "sql_lock_timeouts": 2,
                "sql_snapshot_lock_timeouts": 0,
                "sql_snapshot_states": {"STALE": 12, "FRESH_AT_SAMPLE": 4},
                "supports_sql_snapshot": True,
                "splice_workspace_busy": 3,
                "host_load": {
                    "nproc": 16,
                    "load1": 12.0,
                    "load5": 9.0,
                    "load15": 8.0,
                    "load1_per_cpu": 0.75,
                    "cpu_busy_pct": 65.0,
                    "steal_pct": 0.0,
                    "mem_avail_gib": 76.0,
                },
                "metrics_us": {
                    "read_after_write_daemon_us": [6_200_000, 8_100_000],
                    "read_after_write_open_us": [6_250_000, 8_200_000],
                    "steady_read_daemon_us": [200, 350],
                    "check_write_daemon_us": [5_100_000, 6_000_000],
                    "check_write_open_us": [5_150_000, 6_100_000],
                    "splice_daemon_us": [150_000],
                    "splice_open_us": [160_000],
                    "walk_daemon_us": [5_500_000],
                    "mounts_daemon_us": [100],
                    "sql_daemon_us": [4_000_000],
                    "sql_snapshot_daemon_us": [15_000, 22_000],
                },
                "scheduled_counts": {"splice": 180, "check_write": 180, "read_after_write": 177},
                "sent_counts": {"splice": 180, "check_write": 180, "read_after_write": 177},
                "unsent_counts": {"splice": 0, "check_write": 0, "read_after_write": 0},
                "log": {
                    "slow_op_count": 14,
                    "slow_op_by_op": {"read": 6, "sql": 4, "walk": 4},
                    "last_20_lines": 20,
                    "last_20_slow": 14,
                    "phase_samples_us": {
                        "warm.build": [4_200_000],
                        "warm.flight.wait": [3_100_000],
                        "warm.release": [950_000],
                        "memo.wait": [1_800_000],
                        "sql.store.wait": [2_500_000],
                        "sql.sync": [1_200_000],
                    },
                    "phase_counts": {"sql.store.wait.timeout": 2},
                    "sample_slow_lines": ["registry: slow op read ..."],
                },
                "timing": {
                    "currency_floor_total": 1,
                    "currency_floor_by_trigger": {"cookie_unproven": 1},
                    "currency_vouched": 500,
                    "door_floor_total": 0,
                    "door_vouched": 100,
                },
            },
            "phase_c": {
                "verdict": "PASS",
                "reads_checked": 25,
                "reads_matched": 25,
                "sql_checked": 3,
                "sql_matched": 3,
                "read_diffs": [],
                "sql_diffs": [],
            },
        }
        md = wb.render_markdown(report)
        for needle in (
            "Read of card written 100 ms earlier",
            "`warm.build` after 1-file edit",
            "`sql.store.wait.timeout` lines",
            "`sql` with `snapshot:true`",
            "STALE=12",
            "`memo.wait` max",
            "`slow op` lines over 5 s",
            "`check_write` under ongoing puts",
            "Puts refused with `workspace_busy`",
            "**3** / 4 puts",
            "External edit before put",
            "`write.head`",
            "Currency floor sweeps",
            "Daemon CPU over load phase",
            "12.34 CPU-s",
            "Post-load content equality",
            "225,100",
            "PASS",
        ):
            self.assertIn(needle, md)

    def test_no_stray_daemon_pid_in_phase_a(self) -> None:
        tree = ast.parse(MOD_PATH.read_text())
        for node in ast.walk(tree):
            if isinstance(node, ast.FunctionDef) and node.name == "run_phase_a_warm_build":
                loaded = {
                    n.id
                    for n in ast.walk(node)
                    if isinstance(n, ast.Name) and isinstance(n.ctx, ast.Load)
                }
                self.assertNotIn("daemon_pid", loaded)


if __name__ == "__main__":
    unittest.main()
