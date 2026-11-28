#!/usr/bin/env python3
"""Offline oracle for the single-rank overlap stress harness."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import overlap_stress  # noqa: E402


class OverlapStressOracle(unittest.TestCase):
    def test_phase2_shared_directory_accounts_names(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            results, problems = overlap_stress.run_stress(root, workers=4, seconds=2, phase=2)
        self.assertGreater(sum(item.ops for item in results), 0)
        self.assertEqual(problems, [])

    def test_phase1_private_directories_account_names(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            results, problems = overlap_stress.run_stress(root, workers=4, seconds=1, phase=1)
        self.assertGreater(sum(item.ops for item in results), 0)
        self.assertEqual(problems, [])


if __name__ == "__main__":
    unittest.main()