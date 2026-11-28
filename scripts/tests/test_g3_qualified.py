#!/usr/bin/env python3
"""Track B offline gate: send_fault parsing and daemon reply-drop wiring."""

from __future__ import annotations

import os
import subprocess
import sys
import unittest


class G3QualifiedOffline(unittest.TestCase):
    def test_send_fault_module(self) -> None:
        target = os.environ.get("CARGO_TARGET_DIR", "target-g4")
        repo = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
        r = subprocess.run(
            ["cargo", "test", f"--target-dir={target}", "-p", "rmds", "send_fault"],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_g3_follow_up_doc_exists(self) -> None:
        doc = os.path.join(
            os.path.dirname(__file__), "../../current/g3-follow-up.md"
        )
        with open(doc, encoding="utf-8") as f:
            body = f.read()
        for needle in (
            "Same-tid reply loss",
            "FLUSH_ACK loss",
            "cold standby",
            "reconnect timing",
        ):
            self.assertIn(needle, body)


if __name__ == "__main__":
    unittest.main()