#!/usr/bin/env python3
"""Track B phase 2: daemon same-tid reply loss and FLUSH_ACK loss (offline)."""

from __future__ import annotations

import os
import subprocess
import unittest


class G3ReplyLossOffline(unittest.TestCase):
    def test_send_fault_reply_drop_and_retry(self) -> None:
        target = os.environ.get("CARGO_TARGET_DIR", "target-g4")
        repo = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
        r = subprocess.run(
            [
                "cargo",
                "test",
                f"--target-dir={target}",
                "-p",
                "rmds",
                "send_fault_drops_one_committed_reply",
                "--",
                "--exact",
            ],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_send_fault_flush_ack_drop(self) -> None:
        target = os.environ.get("CARGO_TARGET_DIR", "target-g4")
        repo = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
        r = subprocess.run(
            [
                "cargo",
                "test",
                f"--target-dir={target}",
                "-p",
                "rmds",
                "send_fault_drops_one_flush_ack",
                "--",
                "--exact",
            ],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


if __name__ == "__main__":
    unittest.main()