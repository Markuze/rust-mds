#!/usr/bin/env python3
"""Offline gates for tracks A → B → C (planner, G3 send_fault, G6 handoff)."""

from __future__ import annotations

import os
import subprocess
import sys
import unittest

from cargo_path import cargo_executable, cargo_subprocess_env


def cargo_test(*args: str) -> subprocess.CompletedProcess[str]:
    target = os.environ.get("CARGO_TARGET_DIR", "target-g4")
    repo = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
    return subprocess.run(
        [cargo_executable(), "test", f"--target-dir={target}", *args],
        cwd=repo,
        env=cargo_subprocess_env(),
        text=True,
        capture_output=True,
        check=False,
    )


class TrackAGate(unittest.TestCase):
    def test_metadata_txn_plans(self) -> None:
        r = cargo_test("-p", "engine", "--test", "test_metadata_txn_plans")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_metadata_txn_unit(self) -> None:
        r = cargo_test("-p", "engine", "metadata_txn::")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_concurrent_proof(self) -> None:
        r = cargo_test("-p", "engine", "--lib", "concurrent::")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


class TrackBGate(unittest.TestCase):
    def test_send_fault_parse(self) -> None:
        r = cargo_test("-p", "rmds", "send_fault::tests")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_reply_loss_daemon(self) -> None:
        import importlib.util
        import pathlib

        path = pathlib.Path(__file__).with_name("test_g3_reply_loss.py")
        spec = importlib.util.spec_from_file_location("test_g3_reply_loss", path)
        mod = importlib.util.module_from_spec(spec)
        assert spec.loader
        spec.loader.exec_module(mod)
        suite = unittest.defaultTestLoader.loadTestsFromModule(mod)
        result = unittest.TextTestRunner(stream=open(os.devnull, "w")).run(suite)
        self.assertTrue(result.wasSuccessful(), "test_g3_reply_loss")


class TrackCGate(unittest.TestCase):
    def test_multi_rank_handoff(self) -> None:
        r = cargo_test("-p", "rmds", "multi_rank::tests")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


if __name__ == "__main__":
    unittest.main()