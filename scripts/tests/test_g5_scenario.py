#!/usr/bin/env python3
"""Offline G5 gate: concurrency proof, WAL codec, and in-memory RADOS append.

Does not start the daemon and does not write filesystem ``a``.
"""

from __future__ import annotations

import os
import subprocess
import sys
import unittest

from cargo_path import cargo_executable, cargo_subprocess_env


def cargo(*args: str) -> subprocess.CompletedProcess[str]:
    target = os.environ.get("CARGO_TARGET_DIR", "target-g4")
    env = cargo_subprocess_env()
    repo = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
    cmd = [cargo_executable(), "test", f"--target-dir={target}", *args]
    return subprocess.run(
        cmd,
        cwd=repo,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )


class G5OfflineGate(unittest.TestCase):
    def test_concurrency_proof(self) -> None:
        r = cargo("-p", "engine", "--lib", "concurrent::")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_wal_codec(self) -> None:
        r = cargo("-p", "store", "--test", "test_g5_wal")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_rados_append_fixture(self) -> None:
        r = cargo(
            "-p",
            "store",
            "--lib",
            "g5_bodies_append_through_the_wal_and_streams_commit_apart",
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_daemon_stream_receipt(self) -> None:
        r = cargo(
            "-p",
            "rmds",
            "--bin",
            "ceph-rmds",
            "a_flush_stream_receipt",
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_g5_s_journal_pipeline(self) -> None:
        r = cargo(
            "-p",
            "rmds",
            "--bin",
            "ceph-rmds",
            "pipeline_queues_multiple_submits_before_completion",
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_g5_s_engine_pipeline_depth(self) -> None:
        r = cargo("-p", "engine", "--test", "test_g5_s_pipeline")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_g5_s_hot_dir_overlap(self) -> None:
        r = cargo("-p", "engine", "--test", "test_g5_s_hot_dir")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_g5_serve_hooks(self) -> None:
        r = cargo("-p", "engine", "--lib", "planner_accepts_distinct_names")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_checkpoint_stream_coverage_roundtrip(self) -> None:
        r = cargo(
            "-p",
            "store",
            "--test",
            "test_g2_checkpoint",
            "materialized_checkpoint_roundtrip",
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


if __name__ == "__main__":
    unittest.main()